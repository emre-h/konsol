//! Executes [`AppCommand`]s against the application state. This is the single
//! mutation entry point used by the MCP server, UI buttons and the CLI bridge.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use konsol_core::{
    ActionSpec, AgentMessage, AppCommand, CallerIdentity, CommandError, CommandResult,
    OrchestrationBinding, Panel, PermissionPolicy, RuntimeKind, SendMode, Side, TabSpec, Task,
    TaskCompletion, TaskRole, TaskScope, TaskSpec, TaskStatus, Tone, ToolbarScope, Widget,
    WorktreeRecord, WorktreeRef, clamp_text, display_path, expand_tilde, slugify,
};
use konsol_term::encode;
use regex::Regex;
use serde_json::{Value, json};

use crate::agent_link::{HookKind, classify_hook, hook_session_id};
use crate::app::{App, AppSignal, clock_now};
use crate::attention::AttentionKind;
use crate::config::McpInjectMode;
use crate::worktree;

fn canonical_or_abs(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Everything a merge needs once it leaves the event loop.
#[derive(Debug, Clone)]
pub(crate) struct MergePlan {
    record: WorktreeRecord,
    target: String,
    target_before: String,
    squash: bool,
    message: String,
    verify_cmd: Option<String>,
    verify_timeout: Duration,
    shell: String,
    env: Vec<(String, String)>,
    temp_root: PathBuf,
    remove_after: bool,
}

#[derive(Debug, Clone)]
pub struct MergeResult {
    sha: String,
    summary: String,
    verification: Option<Value>,
}

pub(crate) struct PendingMerge {
    plan: MergePlan,
    reply: tokio::sync::oneshot::Sender<CommandResult>,
}

/// Build the merge in a temporary worktree, verify it there and only then
/// fast-forward the target branch. The user's checkout is never used to run
/// commands and never reset, so concurrent edits in it are safe.
async fn run_merge(plan: &MergePlan) -> Result<MergeResult, String> {
    let repo = Path::new(&plan.record.repo);
    let branch = &plan.record.branch;
    let merge = worktree::prepare_merge(
        repo,
        &plan.temp_root,
        branch,
        &plan.target_before,
        plan.squash,
        &plan.message,
    )
    .await
    .map_err(|e| e.to_string())?;
    let result = async {
        let mut verification = None;
        if let Some(cmd) = plan.verify_cmd.as_deref() {
            // When the merge result equals the task branch, its own worktree is
            // the better place: installed dependencies and build caches exist.
            let task_dir = PathBuf::from(&plan.record.path);
            let dir = if worktree::same_tree(repo, &merge.sha, branch).await && task_dir.is_dir() {
                task_dir
            } else {
                merge.dir.clone()
            };
            let out = crate::app::run_bounded_shell(
                &plan.shell,
                cmd,
                &dir,
                plan.env.clone(),
                plan.verify_timeout,
            )
                .await
                .map_err(|e| format!("merge verification failed to run `{cmd}`: {e}"))?;
            if !out.passed {
                return Err(format!(
                    "merge verification failed for `{cmd}` in {} (exit {:?}); `{}` was not changed: {}",
                    dir.display(),
                    out.exit_code,
                    plan.target,
                    crate::app::cap_verify_output(out.output.trim(), 1200)
                ));
            }
            verification = Some(json!({
                "command": cmd,
                "passed": true,
                "exit_code": out.exit_code,
            }));
        }
        worktree::advance_branch(repo, &plan.target, &plan.target_before, &merge.sha)
            .await
            .map_err(|e| e.to_string())?;
        Ok(MergeResult {
            sha: merge.sha.clone(),
            summary: merge.summary.clone(),
            verification,
        })
    }
    .await;
    worktree::remove_temp_worktree(repo, &merge.dir).await;
    result
}

/// Critical commands always need the user's approval, so agents may not smuggle
/// them in as a shell task or verification command.
fn reject_critical_spec(spec: &TaskSpec, shell_agent: bool) -> Result<(), CommandError> {
    // The prompt of a plain shell task is executed like a command.
    let prompt = if shell_agent { &spec.prompt } else { &None };
    for (field, cmd) in [
        ("command", &spec.command),
        ("verify_cmd", &spec.verify_cmd),
        ("prompt", prompt),
    ] {
        if crate::app::permission_command_is_critical(cmd.as_deref()) {
            return Err(CommandError::new(format!(
                "unauthorized: agent tasks cannot run critical commands via task `{field}`; ask the user"
            )));
        }
    }
    Ok(())
}

impl App {
    fn spec_uses_shell(&self, spec: &TaskSpec) -> bool {
        let agent = spec.agent.as_deref().map(str::trim);
        let agent = agent.filter(|a| !a.is_empty());
        !self.is_non_shell_agent(agent.or(Some(&self.cfg.default_agent)))
    }

    /// Execute a command received over the MCP bus. Long-running commands may
    /// take the reply channel and answer later without blocking the UI.
    pub async fn handle_envelope(&mut self, envelope: konsol_core::CommandEnvelope) {
        let konsol_core::CommandEnvelope {
            caller,
            command,
            reply,
        } = envelope;
        if matches!(
            command,
            AppCommand::WorktreeMerge { .. } | AppCommand::HookEvent { .. }
        ) {
            self.deferred_reply = Some(reply);
            let result = self.execute_command_as(caller, command).await;
            if let Some(reply) = self.deferred_reply.take() {
                let _ = reply.send(result);
            }
        } else {
            let result = self.execute_command_as(caller, command).await;
            let _ = reply.send(result);
        }
    }

    pub async fn execute_command(&mut self, command: AppCommand) -> CommandResult {
        self.execute_command_as(
            CallerIdentity {
                operator: true,
                ..Default::default()
            },
            command,
        )
        .await
    }

    fn verify_caller_identity(
        &self,
        caller: &CallerIdentity,
    ) -> Result<Option<String>, CommandError> {
        let Some(claimed_task) = caller
            .task_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            if caller.operator {
                return Ok(None);
            }
            return Err(CommandError::new(
                "unauthorized: unscoped MCP caller is not authenticated; use a per-task MCP URL or `konsol mcp-bridge`",
            ));
        };
        let Some(expected) = self.task_tokens.get(claimed_task) else {
            return Err(CommandError::new(format!(
                "unauthorized: unknown or inactive task caller '{claimed_task}'"
            )));
        };
        let provided = caller.token.as_deref().unwrap_or("");
        if provided != expected {
            return Err(CommandError::new(format!(
                "unauthorized: invalid per-task token for '{claimed_task}'"
            )));
        }
        Ok(Some(claimed_task.to_string()))
    }

    /// True if `caller_task_id` is allowed to mutate `target_task_id`:
    /// self, any descendant via `parent_id`, or Lead (`Integrator`) in the same
    /// orchestration room.
    fn caller_can_manage_task(&self, caller_task_id: &str, target_task_id: &str) -> bool {
        if caller_task_id == target_task_id {
            return true;
        }
        // Check descendant chain (walk target -> parent_id -> ...).
        let mut cursor = target_task_id;
        for _ in 0..32 {
            let Some(t) = self.tasks.iter().find(|t| t.id == cursor) else {
                break;
            };
            let Some(parent) = t.parent_id.as_deref() else {
                break;
            };
            if parent == caller_task_id {
                return true;
            }
            cursor = parent;
        }
        // Check if caller is Lead (Integrator) in the same orchestration.
        let caller_task = self.tasks.iter().find(|t| t.id == caller_task_id);
        let target_task = self.tasks.iter().find(|t| t.id == target_task_id);
        if let (Some(ct), Some(tt)) = (caller_task, target_task)
            && ct.role == Some(TaskRole::Integrator)
            && let (Some(cb), Some(tb)) = (
                ct.orchestration_id
                    .as_deref()
                    .and_then(OrchestrationBinding::parse),
                tt.orchestration_id
                    .as_deref()
                    .and_then(OrchestrationBinding::parse),
            )
            && cb.orch_id == tb.orch_id
        {
            return true;
        }
        false
    }

    /// True if `from` may inject text into the terminal of `to`: tasks it
    /// manages, its own ancestors, and members of the same room.
    fn may_message_task(&self, from: &str, to: &str) -> bool {
        self.caller_can_manage_task(from, to)
            || self
                .descendants_of(to)
                .into_iter()
                .any(|i| self.tasks[i].id == from)
            || self
                .task_room_id(from)
                .zip(self.task_room_id(to))
                .is_some_and(|(a, b)| a == b)
    }

    pub async fn execute_command_as(
        &mut self,
        caller: CallerIdentity,
        mut command: AppCommand,
    ) -> CommandResult {
        let verified_task = self.verify_caller_identity(&caller)?;
        if let Some(cid) = verified_task.as_deref() {
            let ensure_task_access = |app: &App, target_ref: &str| -> Result<(), CommandError> {
                if let Ok(idx) = app.resolve_task(target_ref) {
                    let tid = &app.tasks[idx].id;
                    if !app.caller_can_manage_task(cid, tid) {
                        return Err(CommandError::new(format!(
                            "unauthorized: task '{cid}' cannot mutate unrelated task '{tid}'"
                        )));
                    }
                }
                Ok(())
            };
            let ensure_tab_access = |app: &App,
                                     tab_ref: Option<&str>|
             -> Result<(), CommandError> {
                if let Ok(tidx) = app.resolve_tab(tab_ref) {
                    match app.tabs[tidx].terminal.task_id.as_deref() {
                        Some(owner_tid) if !app.caller_can_manage_task(cid, owner_tid) => {
                            return Err(CommandError::new(format!(
                                "unauthorized: task '{cid}' cannot drive tab owned by '{owner_tid}'"
                            )));
                        }
                        None => {
                            return Err(CommandError::new(format!(
                                "unauthorized: task '{cid}' cannot drive a user-owned tab"
                            )));
                        }
                        Some(_) => {}
                    }
                }
                Ok(())
            };

            let caller_policy = self
                .tasks
                .iter()
                .find(|t| t.id == cid)
                .map(|t| t.permission_policy)
                .unwrap_or(PermissionPolicy::ReadOnly);

            // Permission requests are strictly user-approved. An agent task may
            // never approve its own (or another task's) pending request, directly
            // or via an action button.
            if matches!(&command, AppCommand::PermissionRespond { .. }) {
                return Err(CommandError::new(
                    "unauthorized: agent tasks cannot approve or reject permission requests; ask the user",
                ));
            }
            if let AppCommand::ActionInvoke { action_id } = &command
                && let Some((origin, action)) = self.find_action(action_id)
            {
                if matches!(&action, ActionSpec::PermissionRespond { .. }) {
                    return Err(CommandError::new(
                        "unauthorized: agent tasks cannot approve or reject permission requests; ask the user",
                    ));
                }
                if caller_policy == PermissionPolicy::ReadOnly
                    && !matches!(
                        &action,
                        ActionSpec::Notify { .. } | ActionSpec::SelectTab { .. }
                    )
                {
                    return Err(CommandError::new(
                        "unauthorized: read-only tasks cannot invoke mutating actions",
                    ));
                }
                match self
                    .tabs
                    .get(origin)
                    .and_then(|t| t.terminal.task_id.as_deref())
                {
                    Some(owner) if self.caller_can_manage_task(cid, owner) => {}
                    Some(owner) => {
                        return Err(CommandError::new(format!(
                            "unauthorized: task '{cid}' cannot invoke actions owned by '{owner}'"
                        )));
                    }
                    None => {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks cannot invoke actions owned by the user's tabs",
                        ));
                    }
                }
            }
            let default_policy = self.cfg.default_permission_policy;
            let clamp_policy = |spec: &mut TaskSpec| {
                let requested = spec
                    .permission_policy
                    .or_else(|| spec.role.map(TaskRole::default_permission_policy))
                    .unwrap_or(default_policy);
                spec.permission_policy = Some(requested.clamp_to(caller_policy));
            };
            let task_cwd = self
                .tasks
                .iter()
                .find(|t| t.id == cid)
                .map(|t| t.cwd.clone())
                .unwrap_or_default();
            let dialog_authorized = |app: &App, dialog: &konsol_core::CustomDialog| -> bool {
                match dialog.creator_task_id.as_deref() {
                    Some(owner) => app.caller_can_manage_task(cid, owner),
                    None => dialog.workspace_cwd.as_deref().is_some_and(|w| {
                        canonical_or_abs(Path::new(w)) == canonical_or_abs(Path::new(&task_cwd))
                    }),
                }
            };

            let check_readonly_child = |app: &App,
                                        spec: &mut TaskSpec|
             -> Result<(), CommandError> {
                if caller_policy != PermissionPolicy::ReadOnly {
                    return Ok(());
                }
                if spec
                    .command
                    .as_deref()
                    .is_some_and(|c| !c.trim().is_empty())
                {
                    return Err(CommandError::new(
                        "unauthorized: read-only tasks cannot spawn command/PTY children",
                    ));
                }
                if matches!(spec.runtime, Some(RuntimeKind::Pty)) {
                    return Err(CommandError::new(
                        "unauthorized: read-only tasks cannot spawn PTY children",
                    ));
                }
                if spec
                    .verify_cmd
                    .as_deref()
                    .is_some_and(|c| !c.trim().is_empty())
                {
                    return Err(CommandError::new(
                        "unauthorized: read-only tasks cannot configure verify_cmd (host shell execution)",
                    ));
                }
                let agent_name = spec
                    .agent
                    .clone()
                    .unwrap_or_else(|| app.cfg.default_agent.clone());
                let acp_cmd = app
                    .cfg
                    .agents
                    .get(&agent_name)
                    .and_then(|a| a.acp_command.as_deref())
                    .map(str::trim)
                    .filter(|c| !c.is_empty());
                let acp_available = acp_cmd.is_some_and(|c| app.program_available(c));
                if !acp_available {
                    return Err(CommandError::new(
                        "unauthorized: read-only tasks require an installed ACP adapter; refusing PTY fallback",
                    ));
                }
                // Force ACP so RuntimeKind::Auto cannot silently fall back
                // to an unrestricted PTY process.
                spec.runtime = Some(RuntimeKind::Acp);
                Ok(())
            };

            match &mut command {
                AppCommand::TaskSend { task, .. }
                | AppCommand::TaskInterrupt { task }
                | AppCommand::TaskCancel { task, .. }
                | AppCommand::TaskSetStatus { task, .. }
                | AppCommand::TaskComplete { task, .. } => {
                    ensure_task_access(self, task)?;
                }
                AppCommand::TaskVerify { task, command } => {
                    ensure_task_access(self, task)?;
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot run verification commands",
                        ));
                    }
                    if !caller.operator && command.as_deref().is_some_and(|c| !c.trim().is_empty())
                    {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks cannot supply an arbitrary verify command override; use the task's configured verify_cmd",
                        ));
                    }
                    if let Ok(idx) = self.resolve_task(task)
                        && self.tasks[idx].permission_policy == PermissionPolicy::ReadOnly
                    {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot run verification commands",
                        ));
                    }
                }
                AppCommand::WorktreeMerge { path, task, .. } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot merge worktrees",
                        ));
                    }
                    if let Some(t) = task.as_deref() {
                        ensure_task_access(self, t)?;
                    } else if let Some(raw_path) = path.as_deref() {
                        let raw = raw_path.trim();
                        let expanded = expand_tilde(raw);
                        let expanded_str = expanded.to_string_lossy().to_string();
                        let owner = self
                            .worktrees
                            .iter()
                            .find(|w| {
                                w.path == raw
                                    || w.path == expanded_str
                                    || Path::new(&w.path) == expanded
                            })
                            .and_then(|w| w.task_id.clone());
                        match owner {
                            Some(tid) => ensure_task_access(self, &tid)?,
                            None => {
                                return Err(CommandError::new(
                                    "unauthorized: agent tasks cannot merge an unowned worktree",
                                ));
                            }
                        }
                    }
                }
                AppCommand::WorktreeRemove { path, .. } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot remove worktrees",
                        ));
                    }
                    let raw = path.trim();
                    let expanded = expand_tilde(raw);
                    let expanded_str = expanded.to_string_lossy().to_string();
                    let owner = self
                        .worktrees
                        .iter()
                        .find(|w| {
                            w.path == raw
                                || w.path == expanded_str
                                || Path::new(&w.path) == expanded
                        })
                        .and_then(|w| w.task_id.clone());
                    match owner {
                        Some(tid) => ensure_task_access(self, &tid)?,
                        None => {
                            return Err(CommandError::new(
                                "unauthorized: agent tasks cannot remove an unowned worktree",
                            ));
                        }
                    }
                }
                AppCommand::WorktreeCreate { repo, .. } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot create worktrees",
                        ));
                    }
                    if let Some(raw) = repo.as_deref() {
                        if canonical_or_abs(Path::new(raw))
                            != canonical_or_abs(Path::new(&task_cwd))
                        {
                            return Err(CommandError::new(
                                "unauthorized: agent tasks may only create worktrees for their own workspace",
                            ));
                        }
                    } else {
                        *repo = Some(task_cwd.clone());
                    }
                }
                AppCommand::TerminalSend { tab, .. }
                | AppCommand::TerminalKey { tab, .. }
                | AppCommand::TerminalInterrupt { tab } => {
                    ensure_tab_access(self, tab.as_deref())?;
                }
                AppCommand::TabClose { tab } => {
                    ensure_tab_access(self, Some(tab.as_str()))?;
                }
                AppCommand::TabCreate { spec, .. } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot open tabs",
                        ));
                    }
                    if !caller.operator {
                        if spec
                            .command
                            .as_deref()
                            .is_some_and(|c| crate::app::permission_command_is_critical(Some(c)))
                        {
                            return Err(CommandError::new(
                                "unauthorized: agent tasks cannot run critical commands via tab_create",
                            ));
                        }
                        let root = self
                            .tasks
                            .iter()
                            .find(|t| t.id == cid)
                            .and_then(|t| {
                                t.worktree
                                    .as_ref()
                                    .map(|w| PathBuf::from(&w.path))
                                    .or_else(|| Some(PathBuf::from(&t.cwd)))
                            })
                            .unwrap_or_else(|| PathBuf::from(&task_cwd));
                        let target = match spec.cwd.as_deref() {
                            Some(raw) => konsol_acp::resolve_scoped_path(&root, raw).map_err(
                                |_| {
                                    CommandError::new(
                                        "unauthorized: agent tasks may only open tabs inside their workspace/worktree",
                                    )
                                },
                            )?,
                            None => std::fs::canonicalize(&root).unwrap_or(root.clone()),
                        };
                        spec.cwd = Some(target.to_string_lossy().into_owned());
                    }
                }
                AppCommand::MessageSend {
                    from, to, deliver, ..
                } => {
                    // Authenticated task callers always send under their verified identity.
                    *from = Some(cid.to_string());
                    if *deliver {
                        let to = to.trim();
                        if to != "*" && to != "orchestrator" {
                            let is_room = self.orchestrations.iter().any(|o| o.id == to);
                            if is_room {
                                if self.task_room_id(cid).as_deref() != Some(to) {
                                    return Err(CommandError::new(format!(
                                        "unauthorized: task '{cid}' cannot broadcast to unrelated room '{to}'"
                                    )));
                                }
                            } else if let Ok(tidx) = self.resolve_task(to) {
                                let target_tid = &self.tasks[tidx].id;
                                let related = self.may_message_task(cid, target_tid);
                                if !related {
                                    return Err(CommandError::new(format!(
                                        "unauthorized: task '{cid}' cannot deliver messages to unrelated task '{target_tid}'"
                                    )));
                                }
                            } else if self.resolve_tab(Some(to)).is_ok() {
                                ensure_tab_access(self, Some(to))?;
                            }
                        }
                    }
                }
                AppCommand::TaskCreate { spec, .. } => {
                    if spec.parent.is_none() {
                        spec.parent = Some(cid.to_string());
                    }
                    check_readonly_child(self, spec)?;
                    reject_critical_spec(spec, self.spec_uses_shell(spec))?;
                    clamp_policy(spec);
                }
                AppCommand::TaskOrchestrate { tasks, .. } => {
                    for spec in tasks {
                        if spec.parent.is_none() {
                            spec.parent = Some(cid.to_string());
                        }
                        check_readonly_child(self, spec)?;
                        reject_critical_spec(spec, self.spec_uses_shell(spec))?;
                        clamp_policy(spec);
                    }
                }
                AppCommand::UiRegisterDialog { dialog } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot manage custom dialogs",
                        ));
                    }
                    if dialog
                        .buttons
                        .iter()
                        .any(|b| matches!(b.action, ActionSpec::PermissionRespond { .. }))
                    {
                        return Err(CommandError::new(
                            "unauthorized: custom dialog buttons cannot use permission_respond",
                        ));
                    }
                    if let Some(existing) = self.custom_dialogs.get(&dialog.id)
                        && !dialog_authorized(self, existing)
                    {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks may only update custom dialogs they created",
                        ));
                    }
                    dialog.creator_task_id = Some(cid.to_string());
                    dialog.workspace_cwd = Some(task_cwd.clone());
                }
                AppCommand::UiRemoveDialog { dialog_id } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot manage custom dialogs",
                        ));
                    }
                    if let Some(existing) = self.custom_dialogs.get(dialog_id)
                        && !dialog_authorized(self, existing)
                    {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks may only remove custom dialogs they created",
                        ));
                    }
                }
                AppCommand::UiOpenDialog { dialog_id } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot manage custom dialogs",
                        ));
                    }
                    if self.overlay.is_some() {
                        return Err(CommandError::new(
                            "unauthorized: cannot open a custom dialog while another overlay is active",
                        ));
                    }
                    let owns_active = self
                        .tabs
                        .get(self.active)
                        .and_then(|t| t.terminal.task_id.as_deref())
                        .is_some_and(|owner| self.caller_can_manage_task(cid, owner));
                    if !owns_active {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks may only open custom dialogs from their active foreground tab",
                        ));
                    }
                    if let Some(existing) = self.custom_dialogs.get(dialog_id)
                        && !dialog_authorized(self, existing)
                    {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks may only open custom dialogs they created",
                        ));
                    }
                }
                AppCommand::ToolbarUpsertButton { scope, cwd, button } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot modify Action Ribbon buttons",
                        ));
                    }
                    if matches!(scope, ToolbarScope::Global) {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks cannot modify global Action Ribbon buttons",
                        ));
                    }
                    if matches!(&button.action, ActionSpec::PermissionRespond { .. }) {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks cannot create permission approval buttons",
                        ));
                    }
                    let target = cwd.clone().unwrap_or_else(|| task_cwd.clone());
                    if canonical_or_abs(Path::new(&target))
                        != canonical_or_abs(Path::new(&task_cwd))
                    {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks may only customize Action Ribbon buttons for their own workspace",
                        ));
                    }
                    *cwd = Some(target);
                }
                AppCommand::ToolbarRemoveButton { scope, cwd, .. } => {
                    if caller_policy == PermissionPolicy::ReadOnly {
                        return Err(CommandError::new(
                            "unauthorized: read-only tasks cannot modify Action Ribbon buttons",
                        ));
                    }
                    if matches!(scope, ToolbarScope::Global) {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks cannot modify global Action Ribbon buttons",
                        ));
                    }
                    let target = cwd.clone().unwrap_or_else(|| task_cwd.clone());
                    if canonical_or_abs(Path::new(&target))
                        != canonical_or_abs(Path::new(&task_cwd))
                    {
                        return Err(CommandError::new(
                            "unauthorized: agent tasks may only customize Action Ribbon buttons for their own workspace",
                        ));
                    }
                    *cwd = Some(target);
                }
                _ => {}
            }
        }
        match command {
            AppCommand::Snapshot => Ok(self.snapshot()),
            AppCommand::UiAddWidget { tab, side, widget } => {
                self.cmd_ui_add_widget(tab, side, widget)
            }
            AppCommand::UiUpdateWidget {
                tab,
                side,
                widget_id,
                patch,
            } => self.cmd_ui_update_widget(tab, side, widget_id, patch),
            AppCommand::UiReplaceWidget {
                tab,
                side,
                widget_id,
                widget,
            } => self.cmd_ui_replace_widget(tab, side, widget_id, widget),
            AppCommand::UiRemoveWidget {
                tab,
                side,
                widget_id,
            } => self.cmd_ui_remove_widget(tab, side, widget_id),
            AppCommand::UiClearPanel {
                tab,
                side,
                keep_system,
            } => self.cmd_ui_clear_panel(tab, side, keep_system),
            AppCommand::UiSetPanelTitle { tab, side, title } => {
                self.cmd_ui_set_panel_title(tab, side, title)
            }
            AppCommand::UiRegisterDialog { dialog } => self.cmd_ui_register_dialog(dialog),
            AppCommand::UiRemoveDialog { dialog_id } => self.cmd_ui_remove_dialog(&dialog_id),
            AppCommand::UiOpenDialog { dialog_id } => self.cmd_ui_open_dialog(&dialog_id),
            AppCommand::ActionInvoke { action_id } => {
                Box::pin(self.invoke_action_async_as(caller.clone(), &action_id)).await
            }
            AppCommand::Notify { message, level } => self.cmd_notify(message, level),

            AppCommand::TabCreate { spec, activate } => self.cmd_tab_create(spec, activate),
            AppCommand::TabSelect { tab } => self.cmd_tab_select(&tab),
            AppCommand::TabRename { tab, title } => self.cmd_tab_rename(&tab, &title),
            AppCommand::TabClose { tab } => self.cmd_tab_close(&tab),
            AppCommand::TabList => Ok(self.tab_list_json()),
            AppCommand::TerminalSend { tab, text, submit } => {
                self.cmd_terminal_send(tab, text, submit)
            }
            AppCommand::TerminalKey { tab, key } => self.cmd_terminal_key(tab, key),
            AppCommand::TerminalRead {
                tab,
                include_scrollback,
                max_lines,
            } => {
                let idx = self.resolve_tab(tab.as_deref())?;
                self.terminal_read_value(idx, include_scrollback, max_lines)
            }
            AppCommand::TerminalInterrupt { tab } => self.cmd_terminal_interrupt(tab),

            AppCommand::TaskCreate { spec, activate } => self.cmd_task_create(spec, activate).await,
            AppCommand::TaskOrchestrate { tasks, activate } => {
                self.cmd_task_orchestrate(tasks, activate).await
            }
            AppCommand::OrchestrationStartAgent { orch_id, agent } => {
                Box::pin(self.cmd_orchestration_start_agent(
                    orch_id,
                    agent,
                    verified_task.as_deref(),
                ))
                .await
            }
            AppCommand::TaskList => Ok(json!({ "tasks": self.tasks, "count": self.tasks.len() })),
            AppCommand::TaskGet { task, waiting } => {
                if waiting {
                    self.note_blocked_waiter(verified_task.as_deref(), &task);
                }
                self.cmd_task_get(&task)
            }
            AppCommand::TaskSend {
                task,
                text,
                submit,
                mode,
            } => self.cmd_task_send(&task, text, submit, mode),
            AppCommand::TaskInterrupt { task } => self.cmd_task_interrupt(&task),
            AppCommand::TaskCancel {
                task,
                close_tab,
                cascade,
            } => self.cmd_task_cancel(&task, close_tab, cascade),
            AppCommand::TaskSetStatus { task, status, note } => {
                self.cmd_task_set_status(&task, status, note)
            }
            AppCommand::TaskComplete {
                task,
                summary,
                files_changed,
                verification,
                risks,
                followups,
            } => self.cmd_task_complete(
                &task,
                summary,
                files_changed,
                verification,
                risks,
                followups,
            ),
            AppCommand::TaskVerify { task, command } => self.cmd_task_verify(&task, command).await,
            AppCommand::HookEvent {
                task,
                tab,
                event,
                message,
                payload,
            } => self.cmd_hook_event(task, tab, event, message, payload),
            AppCommand::PermissionList { pending_only } => self.cmd_permission_list(pending_only),
            AppCommand::PermissionRespond {
                request_id,
                decision,
            } => self.resolve_permission(&request_id, decision),

            AppCommand::MessageSend {
                from,
                to,
                message,
                deliver,
            } => self.cmd_message_send(from, to, message, deliver),
            AppCommand::MessageInbox {
                task,
                unread_only,
                mark_read,
            } => self.cmd_message_inbox(&task, unread_only, mark_read),

            AppCommand::WorktreeCreate { repo, name, base } => {
                self.cmd_worktree_create(repo, name, base).await
            }
            AppCommand::WorktreeList { repo } => self.cmd_worktree_list(repo).await,
            AppCommand::WorktreeRemove {
                path,
                force,
                delete_branch,
            } => self.cmd_worktree_remove(path, force, delete_branch).await,
            AppCommand::WorktreeMerge {
                path,
                task,
                target_branch,
                squash,
                message,
                remove_after,
            } => {
                self.cmd_worktree_merge(path, task, target_branch, squash, message, remove_after)
                    .await
            }
            AppCommand::GitDiff {
                path,
                task,
                max_chars,
            } => self.cmd_git_diff(path, task, max_chars).await,
            AppCommand::ToolbarGet { scope, cwd } => {
                self.cmd_toolbar_get(scope.as_deref(), cwd.as_deref())
            }
            AppCommand::ToolbarUpsertButton { scope, cwd, button } => {
                self.cmd_toolbar_upsert_button(scope, cwd.as_deref(), button)
            }
            AppCommand::ToolbarRemoveButton { scope, cwd, id } => {
                self.cmd_toolbar_remove_button(scope, cwd.as_deref(), &id)
            }
        }
    }

    // ------------------------------------------------------------------
    // UI commands
    // ------------------------------------------------------------------

    fn panel_ref(&self, tab_idx: usize, side: Side) -> Result<&Panel, CommandError> {
        let tab = self
            .tabs
            .get(tab_idx)
            .ok_or_else(|| CommandError::new("tab not found"))?;
        Ok(match side {
            Side::Left => &tab.left,
            Side::Right => &tab.right,
        })
    }

    fn panel_mut(&mut self, tab_idx: usize, side: Side) -> Result<&mut Panel, CommandError> {
        let tab = self
            .tabs
            .get_mut(tab_idx)
            .ok_or_else(|| CommandError::new("tab not found"))?;
        Ok(match side {
            Side::Left => &mut tab.left,
            Side::Right => &mut tab.right,
        })
    }

    /// Action ids are global; reject ids already used by any other widget.
    fn ensure_action_ids_free(
        &self,
        ids: &[String],
        owner_tab_id: &str,
        owner_widget_id: &str,
    ) -> Result<(), CommandError> {
        if ids.is_empty() {
            return Ok(());
        }
        for tab in &self.tabs {
            for panel in [&tab.left, &tab.right] {
                for widget in &panel.widgets {
                    let is_owner =
                        tab.id == owner_tab_id && widget.id.as_deref() == Some(owner_widget_id);
                    if is_owner {
                        continue;
                    }
                    for used in widget.body.action_ids() {
                        if ids.contains(&used) {
                            return Err(CommandError::new(format!(
                                "action id '{used}' is already used by another button; choose a different id"
                            )));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn cmd_ui_add_widget(
        &mut self,
        tab: Option<String>,
        side: Side,
        widget: Widget,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let widget = self.normalize_widget(widget).map_err(CommandError::new)?;
        let tab_id = self.tabs[idx].id.clone();
        let widget_id = widget.id.clone().unwrap_or_default();
        if self.panel_ref(idx, side)?.find_widget(&widget_id).is_some() {
            return Err(CommandError::new(format!(
                "widget id '{widget_id}' already exists in the {} panel of {tab_id} (use ui_update_widget to change it)",
                side.as_str()
            )));
        }
        let action_ids = widget.body.action_ids();
        self.ensure_action_ids_free(&action_ids, &tab_id, &widget_id)?;
        let kind = widget.body.kind_name();
        self.panel_mut(idx, side)?.widgets.push(widget.clone());
        let message = format!(
            "Added '{kind}' widget '{widget_id}' to {} panel of {}",
            side.as_str(),
            self.tabs[idx].title
        );
        self.log_activity(
            "ui",
            message.clone(),
            Tone::Info,
            Some(tab_id.clone()),
            None,
        );
        self.toast(message, Tone::Info);
        Ok(json!({
            "tab_id": tab_id,
            "side": side.as_str(),
            "widget_id": widget_id,
            "action_ids": action_ids,
            "widget": widget,
        }))
    }

    fn cmd_ui_update_widget(
        &mut self,
        tab: Option<String>,
        side: Side,
        widget_id: String,
        patch: konsol_core::WidgetPatch,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let tab_id = self.tabs[idx].id.clone();
        let mut widget = self
            .panel_ref(idx, side)?
            .find_widget(&widget_id)
            .cloned()
            .ok_or_else(|| {
                CommandError::new(format!(
                    "widget '{widget_id}' not found in the {} panel of {tab_id}",
                    side.as_str()
                ))
            })?;
        if let Some(title) = patch.title {
            let trimmed = title.trim();
            widget.title = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(subtitle) = patch.subtitle {
            let trimmed = subtitle.trim();
            widget.subtitle = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(new_body) = patch.body {
            let old_kind = widget.body.kind_name();
            let new_kind = new_body.kind_name();
            if old_kind != new_kind {
                return Err(CommandError::new(format!(
                    "cannot change widget kind from '{old_kind}' to '{new_kind}'; remove and re-add the widget instead"
                )));
            }
            let replacement = self
                .normalize_widget(Widget {
                    id: Some(widget_id.clone()),
                    title: None,
                    subtitle: None,
                    body: new_body,
                })
                .map_err(CommandError::new)?;
            widget.body = replacement.body;
        }
        let widget = self.normalize_widget(widget).map_err(CommandError::new)?;
        let action_ids = widget.body.action_ids();
        self.ensure_action_ids_free(&action_ids, &tab_id, &widget_id)?;
        let panel = self.panel_mut(idx, side)?;
        let Some(slot) = panel
            .widgets
            .iter_mut()
            .find(|w| w.id.as_deref() == Some(widget_id.as_str()))
        else {
            return Err(CommandError::new(format!(
                "widget '{widget_id}' disappeared"
            )));
        };
        *slot = widget.clone();
        let message = format!(
            "Updated widget '{widget_id}' in {} panel of {}",
            side.as_str(),
            self.tabs[idx].title
        );
        self.log_activity("ui", message, Tone::Info, Some(tab_id.clone()), None);
        Ok(json!({
            "tab_id": tab_id,
            "side": side.as_str(),
            "widget_id": widget_id,
            "action_ids": action_ids,
            "widget": widget,
        }))
    }

    fn cmd_ui_replace_widget(
        &mut self,
        tab: Option<String>,
        side: Side,
        widget_id: String,
        widget: Widget,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let widget = self.normalize_widget(widget).map_err(CommandError::new)?;
        let tab_id = self.tabs[idx].id.clone();
        let action_ids = widget.body.action_ids();
        self.ensure_action_ids_free(&action_ids, &tab_id, &widget_id)?;
        let panel = self.panel_mut(idx, side)?;
        let Some(slot) = panel
            .widgets
            .iter_mut()
            .find(|w| w.id.as_deref() == Some(widget_id.as_str()))
        else {
            return Err(CommandError::new(format!("widget '{widget_id}' not found")));
        };
        *slot = widget.clone();
        let message = format!(
            "Replaced widget '{widget_id}' in {} panel of {}",
            side.as_str(),
            self.tabs[idx].title
        );
        self.log_activity("ui", message, Tone::Info, Some(tab_id.clone()), None);
        Ok(json!({
            "tab_id": tab_id,
            "side": side.as_str(),
            "widget_id": widget_id,
            "action_ids": action_ids,
            "widget": widget,
        }))
    }

    fn cmd_ui_remove_widget(
        &mut self,
        tab: Option<String>,
        side: Side,
        widget_id: String,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let tab_id = self.tabs[idx].id.clone();
        let panel = self.panel_mut(idx, side)?;
        let Some(pos) = panel
            .widgets
            .iter()
            .position(|w| w.id.as_deref() == Some(widget_id.as_str()))
        else {
            return Err(CommandError::new(format!(
                "widget '{widget_id}' not found in the {} panel of {tab_id}",
                side.as_str()
            )));
        };
        panel.widgets.remove(pos);
        let remaining = panel.widgets.len();
        let message = format!(
            "Removed widget '{widget_id}' from {} panel of {}",
            side.as_str(),
            self.tabs[idx].title
        );
        self.log_activity("ui", message, Tone::Info, Some(tab_id.clone()), None);
        Ok(json!({
            "tab_id": tab_id,
            "side": side.as_str(),
            "removed": widget_id,
            "remaining": remaining,
        }))
    }

    fn cmd_ui_clear_panel(
        &mut self,
        tab: Option<String>,
        side: Side,
        keep_system: bool,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let tab_id = self.tabs[idx].id.clone();
        let tab_title = self.tabs[idx].title.clone();
        let panel = self.panel_mut(idx, side)?;
        let before = panel.widgets.len();
        if keep_system {
            panel.widgets.retain(|w| w.body.is_system());
        } else {
            panel.widgets.clear();
        }
        let remaining = panel.widgets.len();
        let removed = before - remaining;
        let message = format!(
            "Cleared {removed} widget(s) from {} panel of {tab_title}",
            side.as_str()
        );
        self.log_activity("ui", message, Tone::Info, Some(tab_id.clone()), None);
        Ok(json!({
            "tab_id": tab_id,
            "side": side.as_str(),
            "removed": removed,
            "remaining": remaining,
        }))
    }

    fn cmd_ui_set_panel_title(
        &mut self,
        tab: Option<String>,
        side: Side,
        title: String,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(CommandError::new("panel title must not be empty"));
        }
        if title.chars().count() > 60 {
            return Err(CommandError::new(
                "panel title is too long (max 60 characters)",
            ));
        }
        let tab_id = self.tabs[idx].id.clone();
        self.panel_mut(idx, side)?.title = title.clone();
        Ok(json!({
            "tab_id": tab_id,
            "side": side.as_str(),
            "title": title,
        }))
    }

    fn cmd_notify(&mut self, message: String, level: Tone) -> CommandResult {
        if message.trim().is_empty() {
            return Err(CommandError::new("message must not be empty"));
        }
        self.toast(message.clone(), level);
        if !self.window_focused {
            self.alerts.push(crate::attention::Alert {
                title: "Konsol".to_string(),
                body: message.clone(),
            });
        }
        self.log_activity("notify", message.clone(), level, None, None);
        Ok(json!({ "notified": true, "message": message }))
    }

    // ------------------------------------------------------------------
    // Tabs & terminals
    // ------------------------------------------------------------------

    fn cmd_tab_create(&mut self, spec: TabSpec, activate: bool) -> CommandResult {
        let launch = self.resolve_launch(&spec)?;
        let (_idx, value) = self.create_tab(launch, activate, None)?;
        Ok(value)
    }

    fn cmd_tab_select(&mut self, tab: &str) -> CommandResult {
        let idx = self.resolve_tab(Some(tab))?;
        let (id, title) = {
            let t = &self.tabs[idx];
            (t.id.clone(), t.title.clone())
        };
        self.select_tab(idx);
        Ok(json!({ "active_tab": id, "title": title }))
    }

    fn cmd_tab_rename(&mut self, tab: &str, title: &str) -> CommandResult {
        let idx = self.resolve_tab(Some(tab))?;
        self.rename_tab(idx, title)
    }

    fn cmd_tab_close(&mut self, tab: &str) -> CommandResult {
        let idx = self.resolve_tab(Some(tab))?;
        self.close_tab(idx)
    }

    fn cmd_terminal_send(
        &mut self,
        tab: Option<String>,
        text: String,
        submit: bool,
    ) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        self.write_terminal(idx, &text, submit)?;
        self.mark_task_active_for_tab(idx);
        let tab_id = self.tabs[idx].id.clone();
        Ok(json!({
            "sent": true,
            "tab_id": tab_id,
            "submitted": submit,
            "chars": text.chars().count(),
        }))
    }

    fn cmd_terminal_key(&mut self, tab: Option<String>, key: String) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let bytes = encode::named_key(&key).map_err(CommandError::new)?;
        let tab = &mut self.tabs[idx];
        let title = tab.title.clone();
        let handle = tab
            .terminal
            .handle
            .clone()
            .ok_or_else(|| CommandError::new(format!("tab '{title}' has no terminal")))?;
        if !handle.is_alive() {
            return Err(CommandError::new(format!(
                "terminal of tab '{title}' has exited"
            )));
        }
        tab.scrollback = 0;
        handle.set_scrollback(0);
        handle
            .write(&bytes)
            .map_err(|e| CommandError::new(format!("failed to write key to '{title}': {e}")))?;
        Ok(json!({ "sent": key, "tab_id": tab.id }))
    }

    fn cmd_terminal_interrupt(&mut self, tab: Option<String>) -> CommandResult {
        let idx = self.resolve_tab(tab.as_deref())?;
        let tab = &self.tabs[idx];
        if let Some(acp) = &tab.terminal.acp {
            acp.cancel();
            return Ok(json!({ "interrupted": true, "runtime": "acp", "tab_id": tab.id }));
        }
        let handle = tab
            .terminal
            .handle
            .as_ref()
            .ok_or_else(|| CommandError::new(format!("tab '{}' has no terminal", tab.title)))?;
        handle.interrupt();
        Ok(json!({ "interrupted": true, "runtime": "pty", "tab_id": tab.id }))
    }

    // ------------------------------------------------------------------
    // Tasks
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn orchestration_footer(
        &self,
        task_id: &str,
        title: &str,
        cwd: &Path,
        worktree: Option<&WorktreeRef>,
        role: Option<TaskRole>,
        scope: Option<&TaskScope>,
        verify_cmd: Option<&str>,
        depends_on: &[String],
    ) -> String {
        let url = self
            .mcp_url_for(Some(task_id), None)
            .unwrap_or_else(|| "http://127.0.0.1:7777/mcp".to_string());
        let wt_line = match worktree {
            Some(wt) => format!(
                "\n- Worktree: {} (branch {})\n- Commit your work on this branch before task_complete: only committed work can be merged.",
                wt.path, wt.branch
            ),
            None => String::new(),
        };
        let role_line = match role {
            Some(TaskRole::Explorer) => {
                "\n- Role: explorer (read-only research; do not edit project files)"
            }
            Some(TaskRole::Implementer) => {
                "\n- Role: implementer (edit files within your worktree/scope and verify changes)"
            }
            Some(TaskRole::Reviewer) => {
                "\n- Role: reviewer (inspect diffs/tests and report findings without mutating unrelated files)"
            }
            Some(TaskRole::Integrator) => {
                "\n- Role: integrator (review branches, run full verification, merge cleanly)"
            }
            None => "",
        };
        let scope_line = match scope {
            Some(sc) if !sc.is_empty() => {
                let mut parts = Vec::new();
                if !sc.writable.is_empty() {
                    parts.push(format!("writable=[{}]", sc.writable.join(", ")));
                }
                if !sc.readonly.is_empty() {
                    parts.push(format!("readonly=[{}]", sc.readonly.join(", ")));
                }
                format!("\n- Scope contract: {}", parts.join("; "))
            }
            _ => String::new(),
        };
        let verify_line = match verify_cmd {
            Some(cmd) if !cmd.trim().is_empty() => {
                format!(
                    "\n- Verification gate: `{cmd}` (Konsol runs this automatically on completion)"
                )
            }
            _ => String::new(),
        };
        let mut deps_block = String::new();
        if !depends_on.is_empty() {
            let mut dep_lines = Vec::new();
            for dep_id in depends_on {
                if let Some(dep) = self.tasks.iter().find(|t| &t.id == dep_id) {
                    let wt = dep
                        .worktree
                        .as_ref()
                        .map(|w| format!(" · branch {}", w.branch))
                        .unwrap_or_default();
                    let summary = dep
                        .completion
                        .as_ref()
                        .map(|c| clamp_text(&c.summary, 160))
                        .or_else(|| dep.note.clone())
                        .unwrap_or_else(|| dep.status.label().to_string());
                    dep_lines.push(format!(
                        "  - {} (\"{}\"{}): {}",
                        dep.id, dep.title, wt, summary
                    ));
                }
            }
            if !dep_lines.is_empty() {
                deps_block = format!("\n- Completed dependencies:\n{}", dep_lines.join("\n"));
            }
        }
        let cwd = cwd.display();
        format!(
            "\n\n---\n[Konsol orchestration context]\nYou are task {task_id} (\"{title}\") running inside the Konsol workspace.\n- Workspace: {cwd}{wt_line}{role_line}{scope_line}{verify_line}{deps_block}\n- Konsol MCP endpoint (per-task token authenticated): {url}\nWith Konsol MCP tools:\n- Submit structured completion when finished: task_complete (summary, files_changed, verification, risks, followups).\n- Report progress: task_set_status (status: working|waiting|failed, note) — use task_complete to finish.\n- Communicate: message_send (to: \"orchestrator\" or \"*\") and message_inbox (task defaults to \"{task_id}\").\n- Delegate sub-work: delegate_task (parent defaults to \"{task_id}\", supports role/scope/depends_on/verify_cmd/runtime).\n- Inspect diffs & merge: git_diff, worktree_list, worktree_merge.\n- Stay strictly inside your workspace/scope; ask the orchestrator via message_send if you need changes outside it."
        )
    }

    async fn create_worktree_impl(
        &mut self,
        repo_root: &Path,
        name: &str,
        base: Option<&str>,
        task_id: Option<&str>,
        log: bool,
    ) -> Result<WorktreeRecord, CommandError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(CommandError::new("worktree name must not be empty"));
        }
        let base = base.map(str::trim).filter(|s| !s.is_empty());
        let base_slug = slugify(name);
        let repo_name = repo_root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "repo".to_string());
        let root = self.cfg.worktree_root();
        let mut chosen: Option<(String, PathBuf)> = None;
        for n in 1..=100u32 {
            let slug = if n == 1 {
                base_slug.clone()
            } else {
                format!("{base_slug}-{n}")
            };
            let branch = format!("konsol/{slug}");
            let path = root.join(&repo_name).join(&slug);
            if path.exists() || worktree::branch_exists(repo_root, &branch).await {
                continue;
            }
            chosen = Some((branch, path));
            break;
        }
        let (branch, path) = chosen.ok_or_else(|| {
            CommandError::new("could not find a free worktree/branch name after 100 attempts")
        })?;
        let base_ref = base.unwrap_or("HEAD");
        let base_sha = worktree::rev_parse(repo_root, base_ref)
            .await
            .map_err(|e| CommandError::new(e.to_string()))?;
        worktree::add_worktree(repo_root, &path, &branch, Some(&base_sha))
            .await
            .map_err(|e| CommandError::new(e.to_string()))?;
        let record = WorktreeRecord {
            id: self.next_id("wt"),
            name: name.to_string(),
            branch,
            path: path.to_string_lossy().into_owned(),
            repo: repo_root.to_string_lossy().into_owned(),
            base: base.map(str::to_string),
            base_sha: Some(base_sha),
            task_id: task_id.map(str::to_string),
            created_at: clock_now(),
        };
        self.worktrees.push(record.clone());
        if self.cfg.features.env_files {
            // Best effort: the worktree is usable without them.
            match crate::worktree_setup::copy_env_files(repo_root, &path).await {
                Ok(files) if files.is_empty() => {}
                Ok(files) => self.log_activity(
                    "worktree",
                    format!("Copied {} environment file(s) into {name}", files.len()),
                    Tone::Info,
                    None,
                    task_id.map(str::to_string),
                ),
                Err(err) => {
                    tracing::warn!("copying environment files failed: {err:#}");
                    self.log_activity(
                        "worktree",
                        format!("Not all environment files were copied into {name}"),
                        Tone::Warning,
                        None,
                        task_id.map(str::to_string),
                    );
                }
            }
        }
        if log {
            let message = format!(
                "Created worktree {} ({})",
                display_path(&path),
                record.branch
            );
            self.log_activity(
                "worktree",
                message,
                Tone::Info,
                None,
                task_id.map(str::to_string),
            );
        }
        Ok(record)
    }

    async fn cmd_task_create(&mut self, spec: TaskSpec, activate: bool) -> CommandResult {
        let title = spec.title.trim().to_string();
        if title.is_empty() {
            return Err(CommandError::new("title must not be empty"));
        }
        if title.chars().count() > 120 {
            return Err(CommandError::new("title is too long (max 120 characters)"));
        }
        if spec.prompt.is_some() && spec.command.is_some() {
            return Err(CommandError::new(
                "provide either `prompt` (agent task) or `command` (shell task), not both",
            ));
        }

        // Resolve DAG dependencies (`depends_on`) to canonical task ids.
        let mut resolved_deps: Vec<String> = Vec::new();
        let mut unmet_deps: Vec<String> = Vec::new();
        for dep_ref in &spec.depends_on {
            let trimmed = dep_ref.trim();
            if trimmed.is_empty() {
                continue;
            }
            let dep_idx = self.resolve_task(trimmed)?;
            let dep = &self.tasks[dep_idx];
            if matches!(dep.status, TaskStatus::Failed | TaskStatus::Cancelled) {
                return Err(CommandError::new(format!(
                    "cannot create task '{title}': dependency '{}' ({}) is already {}",
                    dep.id,
                    dep.title,
                    dep.status.label()
                )));
            }
            if dep.status != TaskStatus::Done {
                unmet_deps.push(dep.id.clone());
            }
            if !resolved_deps.contains(&dep.id) {
                resolved_deps.push(dep.id.clone());
            }
        }

        let base_cwd = self.resolve_cwd(spec.cwd.as_deref())?;
        let task_id = self.next_id("task");
        let permission_policy = spec
            .permission_policy
            .or_else(|| spec.role.map(TaskRole::default_permission_policy))
            .unwrap_or(self.cfg.default_permission_policy);
        let max_verify_retries = spec
            .max_verify_retries
            .unwrap_or(self.cfg.max_verify_retries);
        let verify_cmd = spec
            .verify_cmd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if permission_policy == PermissionPolicy::ReadOnly && verify_cmd.is_some() {
            return Err(CommandError::new(
                "read-only tasks cannot configure verify_cmd (host shell execution)",
            ));
        }

        // If any dependency has not finished yet OR all concurrency slots are
        // busy, queue the task without spawning a tab/worktree yet;
        // `schedule_dependents()` will start it automatically.
        let capacity_wait = self.available_task_slots() == 0;
        if !unmet_deps.is_empty() || capacity_wait {
            let queued_note = if !unmet_deps.is_empty() {
                format!("waiting on {}", unmet_deps.join(", "))
            } else {
                format!(
                    "queued: concurrency limit ({} active, max {})",
                    self.active_task_count(),
                    self.cfg.max_concurrent_tasks
                )
            };
            let mut deferred = spec.clone();
            deferred.depends_on = resolved_deps.clone();
            deferred.activate = Some(activate);
            let now = clock_now();
            let task = Task {
                id: task_id.clone(),
                title: title.clone(),
                prompt: spec.prompt.clone(),
                agent: spec.agent.clone(),
                command: spec.command.clone(),
                status: TaskStatus::Queued,
                tab_id: None,
                terminal_id: None,
                cwd: base_cwd.to_string_lossy().into_owned(),
                repo: None,
                worktree: None,
                note: Some(queued_note.clone()),
                exit_code: None,
                parent_id: spec
                    .parent
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_string),
                queue: Vec::new(),
                parent_notified: false,
                parent_needs_input_notified: false,
                wake_notices: Vec::new(),
                role: spec.role,
                scope: spec.scope.clone(),
                depends_on: resolved_deps.clone(),
                verify_cmd,
                max_verify_retries,
                permission_policy,
                runtime: spec.runtime.unwrap_or(self.cfg.default_runtime),
                acp_session_id: None,
                completion: None,
                verification: None,
                verifying: false,
                verify_epoch: 0,
                pending_spec: Some(deferred),
                model: spec.model.clone(),
                effort: spec.effort,
                orchestration_id: spec.orchestration_id.clone(),
                created_at: now.clone(),
                updated_at: now,
            };
            self.tasks.push(task.clone());
            if let Some(binding) = &spec.orchestration_id {
                self.link_task_to_orchestration(binding, &task_id, None);
            }
            if capacity_wait {
                self.toast(
                    format!("'{title}' is queued: all task slots are busy"),
                    Tone::Info,
                );
            }
            self.log_activity(
                "task",
                format!("Queued task '{title}' ({queued_note})"),
                Tone::Info,
                None,
                Some(task_id.clone()),
            );
            self.persist_state(
                Some("task_queued"),
                Some(json!({
                    "task_id": task_id,
                    "depends_on": resolved_deps,
                    "reason": queued_note
                })),
            );
            return Ok(json!({
                "task": task,
                "task_id": task_id,
                "queued": true,
                "waiting_on": unmet_deps,
                "reason": queued_note,
                "status": task.status.label(),
            }));
        }

        self.launch_task_now(
            task_id,
            spec,
            resolved_deps,
            base_cwd,
            activate,
            permission_policy,
            max_verify_retries,
            verify_cmd,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_task_now(
        &mut self,
        task_id: String,
        spec: TaskSpec,
        resolved_deps: Vec<String>,
        base_cwd: PathBuf,
        activate: bool,
        permission_policy: PermissionPolicy,
        max_verify_retries: u32,
        verify_cmd: Option<String>,
        existing_idx: Option<usize>,
    ) -> CommandResult {
        let title = spec.title.trim().to_string();
        let mut work_dir = base_cwd.clone();
        let mut repo_field: Option<String> = None;
        let mut worktree_ref: Option<WorktreeRef> = None;
        let mut created_worktree: Option<WorktreeRecord> = None;
        if spec.worktree {
            let repo_root = worktree::repo_root(&base_cwd)
                .await
                .map_err(|e| CommandError::new(e.to_string()))?;
            let explicit_base = spec
                .base
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let base_override = match explicit_base {
                Some(base) => Some(base),
                None => {
                    self.dependency_base(&repo_root, &resolved_deps, &task_id)
                        .await?
                }
            };
            let record = self
                .create_worktree_impl(
                    &repo_root,
                    &title,
                    base_override.as_deref(),
                    Some(&task_id),
                    false,
                )
                .await?;
            work_dir = PathBuf::from(&record.path);
            repo_field = Some(record.repo.clone());
            worktree_ref = Some(WorktreeRef {
                name: record.name.clone(),
                branch: record.branch.clone(),
                path: record.path.clone(),
                base: record.base.clone(),
                base_sha: record.base_sha.clone(),
                merged_sha: None,
            });
            created_worktree = Some(record);
        }

        // Ensure per-task identity token exists before building orchestration_footer / MCP URL.
        self.ensure_task_token(&task_id);

        let mut prompt_to_send: Option<String> = None;
        let prep_result: Result<_, CommandError> = (|| {
            if let Some(command) = spec.command.as_deref() {
                let command = command.trim();
                if command.is_empty() {
                    return Err(CommandError::new("command must not be empty"));
                }
                let launch = crate::app::Launch {
                    program: self.cfg.shell(),
                    args: vec!["-c".to_string(), command.to_string()],
                    label: "sh -c".to_string(),
                    agent: None,
                    title: title.clone(),
                    startup_delay_ms: 0,
                    cwd: work_dir.clone(),
                    runtime: RuntimeKind::Pty,
                    acp_command: None,
                    acp_args: Vec::new(),
                    mcp_inject: McpInjectMode::None,
                    ready_pattern: None,
                    resume_session_id: None,
                    model: None,
                    effort: konsol_core::EffortLevel::Default,
                    role_label: None,
                    remote: false,
                    permission_policy: None,
                    family: None,
                    env: Vec::new(),
                    setup: None,
                };
                Ok((
                    launch,
                    None,
                    Some(command.to_string()),
                    0u64,
                    None,
                    TaskStatus::Working,
                ))
            } else {
                let agent_name = spec
                    .agent
                    .clone()
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| self.cfg.default_agent.clone());
                let wanted = agent_name;
                // A conversation belongs to the account that started it.
                let agent_name = if spec.resume_session_id.is_some() {
                    wanted.clone()
                } else {
                    self.with_fallback(&wanted)
                };
                let same_models = self.agent_family(&agent_name) == self.agent_family(&wanted);
                let runtime_override = spec.runtime.or_else(|| {
                    if spec.prompt.is_none() {
                        Some(RuntimeKind::Pty)
                    } else {
                        None
                    }
                });
                let mut launch = self.launch_for_agent(
                    &agent_name,
                    Some(title.clone()),
                    work_dir.clone(),
                    runtime_override,
                )?;
                launch.model = spec.model.clone().filter(|_| same_models);
                launch.effort = spec.effort;
                launch.role_label = spec.role.map(|r| r.as_str().to_string());
                launch.permission_policy = Some(permission_policy);
                if created_worktree.is_some() {
                    launch.setup = self.setup_command_for(&base_cwd);
                }
                // Agents bind a session to its folder, and a new worktree is a new one.
                launch.resume_session_id = spec
                    .resume_session_id
                    .clone()
                    .filter(|_| launch.runtime == RuntimeKind::Acp || created_worktree.is_none());
                let delay = launch.startup_delay_ms;
                let ready_pat = launch.ready_pattern.clone();
                let agent_field = launch.agent.clone().or(Some(agent_name.clone()));
                if let Some(prompt) = spec.prompt.as_deref() {
                    let prompt = prompt.trim();
                    if !prompt.is_empty() {
                        let mut full = prompt.to_string();
                        if self.cfg.inject_agent_context
                            && self.is_non_shell_agent(Some(&agent_name))
                        {
                            full.push_str(&self.orchestration_footer(
                                &task_id,
                                &title,
                                &work_dir,
                                worktree_ref.as_ref(),
                                spec.role,
                                spec.scope.as_ref(),
                                verify_cmd.as_deref(),
                                &resolved_deps,
                            ));
                        }
                        prompt_to_send = Some(full);
                    }
                }
                Ok((
                    launch,
                    agent_field,
                    None,
                    delay,
                    ready_pat,
                    TaskStatus::Starting,
                ))
            }
        })();

        let (launch, agent_field, command_field, startup_delay, ready_pattern, initial_status) =
            match prep_result {
                Ok(v) => v,
                Err(err) => {
                    if let Some(record) = &created_worktree {
                        let _ = worktree::remove_worktree(
                            Path::new(&record.repo),
                            Path::new(&record.path),
                            true,
                        )
                        .await;
                        let _ =
                            worktree::delete_branch(Path::new(&record.repo), &record.branch).await;
                        self.worktrees.retain(|w| w.id != record.id);
                    }
                    return Err(err);
                }
            };

        let effective_runtime = launch.runtime;
        let (tab_idx, tab_value) = match self.create_tab(launch, activate, Some(task_id.clone())) {
            Ok(value) => value,
            Err(err) => {
                // Roll back a worktree + branch that has no task to attach to.
                if let Some(record) = &created_worktree {
                    let _ = worktree::remove_worktree(
                        Path::new(&record.repo),
                        Path::new(&record.path),
                        true,
                    )
                    .await;
                    let _ = worktree::delete_branch(Path::new(&record.repo), &record.branch).await;
                    self.worktrees.retain(|w| w.id != record.id);
                }
                return Err(err);
            }
        };
        let tab_id = tab_value
            .get("tab_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let terminal_id = tab_value
            .get("terminal_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let now = clock_now();
        let task = Task {
            id: task_id.clone(),
            title: title.clone(),
            prompt: spec.prompt.clone(),
            agent: agent_field,
            command: command_field,
            status: initial_status,
            tab_id: Some(tab_id.clone()),
            terminal_id: Some(terminal_id.clone()),
            cwd: work_dir.to_string_lossy().into_owned(),
            repo: repo_field,
            worktree: worktree_ref.clone(),
            note: None,
            exit_code: None,
            parent_id: spec
                .parent
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            queue: Vec::new(),
            parent_notified: false,
            parent_needs_input_notified: false,
            wake_notices: Vec::new(),
            role: spec.role,
            scope: spec.scope.clone(),
            depends_on: resolved_deps,
            verify_cmd,
            max_verify_retries,
            permission_policy,
            runtime: effective_runtime,
            acp_session_id: spec.resume_session_id.clone(),
            completion: None,
            verification: None,
            verifying: false,
            verify_epoch: 0,
            pending_spec: None,
            model: spec.model.clone(),
            effort: spec.effort,
            orchestration_id: spec.orchestration_id.clone(),
            created_at: existing_idx
                .and_then(|i| self.tasks.get(i).map(|t| t.created_at.clone()))
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        if let Some(idx) = existing_idx {
            self.tasks[idx] = task.clone();
        } else {
            self.tasks.push(task.clone());
        }
        if let Some(binding) = &spec.orchestration_id {
            self.link_task_to_orchestration(binding, &task_id, Some(&tab_id));
        }
        if let Some(acp) = self.tabs.get(tab_idx).and_then(|t| t.terminal.acp.clone()) {
            let scope = self
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .and_then(|t| t.scope.clone());
            acp.set_fs_policy(self.effective_permission_policy(permission_policy), scope);
        }

        let shell_agent = !self.is_non_shell_agent(task.agent.as_deref());
        // Flush any Comms messages queued while this orchestration member was unstarted.
        if let Some(binding) = spec
            .orchestration_id
            .as_deref()
            .and_then(OrchestrationBinding::parse)
            && let Some(queued_msgs) = self.pending_member_messages.remove(&binding.agent_id)
            && let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id)
        {
            // A plain shell would execute them; they stay in the inbox.
            if !shell_agent {
                t.queue.extend(queued_msgs);
            }
        }

        let prompt_scheduled = prompt_to_send.is_some();
        if let Some(prompt) = prompt_to_send {
            if effective_runtime == RuntimeKind::Acp {
                // ACP handles readiness deterministically via handshake Notify — no sleep!
                let _ = self.write_terminal(tab_idx, &prompt, true);
                if let Some(t) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    t.status = TaskStatus::Working;
                    t.updated_at = clock_now();
                }
            } else {
                let signal_tx = self.signal_tx.clone();
                let tab_id_c = tab_id.clone();
                let task_id_c = task_id.clone();
                let terminal_id_c = terminal_id.clone();
                let title_c = title.clone();
                let auto_trust_flag = self.auto_mode_flag.clone();
                auto_trust_flag.store(self.cfg.auto_mode, std::sync::atomic::Ordering::Relaxed);
                let delay = Duration::from_millis(startup_delay);
                let pty_handle = self.tabs[tab_idx].terminal.handle.clone();
                let ready_re = ready_pattern.as_deref().and_then(|p| Regex::new(p).ok());
                let setup_done = self.setup_tabs.get(&tab_id).cloned();
                tokio::spawn(async move {
                    if let Some(handle) = pty_handle {
                        if let Some(done) = setup_done {
                            while handle.is_alive() && !crate::worktree_setup::setup_ended(&done) {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                            }
                        }
                        let initial_wait = if ready_re.is_some() {
                            Duration::from_millis(200)
                        } else {
                            delay
                        };
                        if !initial_wait.is_zero() {
                            tokio::time::sleep(initial_wait).await;
                        }
                        let start = std::time::Instant::now();
                        let max_gate_wait = Duration::from_secs(300);
                        let max_ready_wait = Duration::from_millis(startup_delay.max(5_000));
                        let mut blocked_notified = false;
                        let mut auto_trust_attempts = 0usize;
                        let mut last_trust_send: Option<std::time::Instant> = None;
                        let mut auto_trusted = false;
                        let mut trust_logged = false;
                        while handle.is_alive() {
                            let screen = handle.screen_text(false, 45);
                            if let Some(reason) = detect_interactive_gate(&screen) {
                                if auto_trust_flag.load(std::sync::atomic::Ordering::Relaxed)
                                    && reason == FOLDER_TRUST_REASON
                                    && !blocked_notified
                                    && auto_trust_attempts < 6
                                {
                                    if last_trust_send.is_none_or(|t| {
                                        t.elapsed() >= crate::app::TRUST_RESEND_INTERVAL
                                    }) {
                                        let input = folder_trust_confirm_input(
                                            &screen,
                                            auto_trust_attempts,
                                        );
                                        if handle.write(&input).is_ok() {
                                            auto_trusted = true;
                                        }
                                        auto_trust_attempts += 1;
                                        last_trust_send = Some(std::time::Instant::now());
                                    }
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                    continue;
                                }
                                if !blocked_notified {
                                    blocked_notified = true;
                                    let _ = signal_tx.send(AppSignal::PromptBlocked {
                                        tab_id: tab_id_c.clone(),
                                        task_id: task_id_c.clone(),
                                        reason: reason.to_string(),
                                    });
                                }
                                if start.elapsed() >= max_gate_wait {
                                    let _ = signal_tx.send(AppSignal::PromptTimedOut {
                                        tab_id: tab_id_c.clone(),
                                        task_id: task_id_c.clone(),
                                        reason: reason.to_string(),
                                    });
                                    return;
                                }
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                continue;
                            }
                            if auto_trusted && !trust_logged {
                                trust_logged = true;
                                let _ = signal_tx.send(AppSignal::TrustAutoConfirmed {
                                    tab_id: tab_id_c.clone(),
                                    task_id: Some(task_id_c.clone()),
                                    title: title_c.clone(),
                                });
                            }
                            // Nothing rendered yet: the CLI is still starting. Typing
                            // now could answer a trust prompt it is about to show.
                            if screen.trim().is_empty() && start.elapsed() < max_ready_wait {
                                tokio::time::sleep(Duration::from_millis(100)).await;
                                continue;
                            }
                            if blocked_notified || auto_trusted {
                                // Trust/setup prompt was just cleared; let the real
                                // agent prompt box finish rendering before typing into it.
                                tokio::time::sleep(Duration::from_millis(800)).await;
                                let after = handle.screen_text(false, 45);
                                if detect_interactive_gate(&after).is_some() {
                                    continue;
                                }
                                break;
                            }
                            if let Some(re) = &ready_re {
                                if re.is_match(&screen) || start.elapsed() >= max_ready_wait {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(100)).await;
                            } else {
                                break;
                            }
                        }
                        if !handle.is_alive() {
                            return;
                        }
                    } else if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    let _ = signal_tx.send(AppSignal::SendPrompt {
                        tab_id: tab_id_c,
                        terminal_id: terminal_id_c,
                        text: prompt,
                    });
                });
            }
        } else if effective_runtime == RuntimeKind::Pty {
            self.spawn_auto_trust_watcher(tab_idx);
        }

        let actor = match (&task.agent, &task.command) {
            (Some(agent), _) => {
                if effective_runtime == RuntimeKind::Acp {
                    format!("{agent} [acp]")
                } else {
                    agent.clone()
                }
            }
            (_, Some(command)) => format!("sh: {}", clamp_text(command, 32)),
            _ => "shell".to_string(),
        };
        let message = format!("Started task '{title}' ({actor})");
        self.log_activity(
            "task",
            message,
            Tone::Info,
            Some(tab_id.clone()),
            Some(task_id.clone()),
        );
        if !activate {
            self.toast(format!("Started task: {title}"), Tone::Info);
        }
        self.persist_state(
            Some("task_started"),
            Some(
                json!({"task_id": task_id, "title": title, "runtime": effective_runtime.as_str()}),
            ),
        );

        let final_task = self
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .cloned()
            .unwrap_or(task);

        Ok(json!({
            "task": final_task,
            "task_id": task_id,
            "tab_id": tab_id,
            "terminal_id": terminal_id,
            "runtime": effective_runtime.as_str(),
            "worktree": worktree_ref,
            "prompt_scheduled": prompt_scheduled,
            "status": final_task.status.label(),
        }))
    }

    /// Git revision a dependent worktree must start from so it contains the
    /// work of all its dependencies. `None` means the repository's HEAD.
    async fn dependency_base(
        &mut self,
        repo: &Path,
        deps: &[String],
        task_id: &str,
    ) -> Result<Option<String>, CommandError> {
        let err = |e: anyhow::Error| CommandError::new(e.to_string());
        let mut revs: Vec<String> = Vec::new();
        for dep_id in deps {
            let Some(dep) = self.tasks.iter().find(|t| &t.id == dep_id) else {
                continue;
            };
            let title = dep.title.clone();
            let Some(wt) = dep.worktree.clone() else {
                // It worked in the main checkout: commits are part of HEAD, but
                // edits there may be the user's own, so they are not copied.
                if Path::new(&dep.cwd).starts_with(repo)
                    && worktree::status_porcelain(repo)
                        .await
                        .is_ok_and(|s| !s.trim().is_empty())
                {
                    self.log_activity(
                        "worktree",
                        format!("Dependency '{title}' ran without a worktree; uncommitted changes in the main checkout are not included"),
                        Tone::Warning,
                        None,
                        Some(task_id.to_string()),
                    );
                }
                continue;
            };
            let dir = Path::new(&wt.path);
            let snapshot = if dir.is_dir() {
                worktree::snapshot_uncommitted(dir).await.map_err(err)?
            } else {
                None
            };
            let rev = if let Some(sha) = snapshot {
                self.log_activity(
                    "worktree",
                    format!("Dependency '{title}' has uncommitted work; continuing from a snapshot of it"),
                    Tone::Warning,
                    None,
                    Some(task_id.to_string()),
                );
                sha
            } else if worktree::branch_exists(repo, &wt.branch).await {
                wt.branch.clone()
            } else if let Some(sha) = wt.merged_sha {
                sha
            } else {
                return Err(CommandError::new(format!(
                    "branch '{}' of dependency '{title}' was deleted without being merged",
                    wt.branch
                )));
            };
            if !worktree::is_ancestor(repo, &rev, "HEAD").await && !revs.contains(&rev) {
                revs.push(rev);
            }
        }
        match revs.as_slice() {
            [] => Ok(None),
            // Start from the dependency itself only if that loses nothing of HEAD.
            [rev] if worktree::is_ancestor(repo, "HEAD", rev).await => Ok(revs.pop()),
            _ => worktree::combined_base_commit(repo, &revs, &self.cfg.worktree_root())
                .await
                .map(Some)
                .map_err(err),
        }
    }

    /// Remember that a task is blocked waiting for `target`. Callers without a
    /// verified identity count as the target's parent.
    fn note_blocked_waiter(&mut self, caller: Option<&str>, target: &str) {
        let Ok(target) = self.resolve_task(target) else {
            return;
        };
        let waiter = caller.or(self.tasks[target].parent_id.as_deref());
        if let Some(waiter) = waiter.and_then(|w| self.resolve_task(w).ok())
            && waiter != target
        {
            let id = self.tasks[waiter].id.clone();
            self.blocked_waiters.insert(id, std::time::Instant::now());
        }
    }

    /// Tasks occupying a concurrency slot. Idle/waiting tasks do not count, and
    /// neither do tasks blocked in a wait call: otherwise parents could take
    /// every slot and wait forever for children that can never start.
    fn active_task_count(&self) -> usize {
        // Waiters poll every 200 ms; allow for a busy event loop.
        let blocked = |id: &str| {
            self.blocked_waiters
                .get(id)
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
        };
        self.tasks
            .iter()
            .filter(|t| {
                matches!(t.status, TaskStatus::Starting | TaskStatus::Working) && !blocked(&t.id)
            })
            .count()
    }

    fn available_task_slots(&self) -> usize {
        let max = self.cfg.max_concurrent_tasks;
        if max == 0 {
            usize::MAX
        } else {
            max.saturating_sub(self.active_task_count() + self.ready_queued_tasks.len())
        }
    }

    /// Inspect all `Queued` tasks with `depends_on`: transitively cancel any
    /// whose dependency failed/cancelled, and enqueue ready tasks onto
    /// `self.ready_queued_tasks` up to the concurrency limit.
    pub(crate) fn schedule_dependents(&mut self) -> bool {
        let mut any_changed = false;
        loop {
            let mut round_changed = false;
            let mut to_cancel: Vec<(usize, String)> = Vec::new();
            let mut to_start: Vec<String> = Vec::new();

            for (i, task) in self.tasks.iter().enumerate() {
                if task.status != TaskStatus::Queued || task.pending_spec.is_none() {
                    continue;
                }
                let mut failed_dep: Option<String> = None;
                let mut all_done = true;
                for dep_id in &task.depends_on {
                    match self.tasks.iter().find(|t| &t.id == dep_id) {
                        Some(dep) if dep.status == TaskStatus::Done => {}
                        Some(dep)
                            if matches!(dep.status, TaskStatus::Failed | TaskStatus::Cancelled) =>
                        {
                            failed_dep = Some(format!("{} ({})", dep.id, dep.status.label()));
                            all_done = false;
                            break;
                        }
                        _ => {
                            all_done = false;
                        }
                    }
                }
                if let Some(reason) = failed_dep {
                    to_cancel.push((i, reason));
                } else if all_done && !self.ready_queued_tasks.contains(&task.id) {
                    to_start.push(task.id.clone());
                }
            }

            for (idx, reason) in to_cancel {
                let (tid, title) = {
                    let t = &mut self.tasks[idx];
                    t.status = TaskStatus::Cancelled;
                    t.pending_spec = None;
                    t.verifying = false;
                    t.note = Some(format!("dependency failed: {reason}"));
                    t.updated_at = clock_now();
                    (t.id.clone(), t.title.clone())
                };
                self.log_activity(
                    "task",
                    format!("Cancelled queued task '{title}': dependency {reason}"),
                    Tone::Warning,
                    None,
                    Some(tid),
                );
                self.notify_parent_if_needed(idx);
                round_changed = true;
            }
            let mut free = self.available_task_slots();
            for tid in to_start {
                if free == 0 {
                    break;
                }
                if !self.ready_queued_tasks.contains(&tid) {
                    self.ready_queued_tasks.push(tid);
                    free = free.saturating_sub(1);
                    round_changed = true;
                }
            }
            if !round_changed {
                break;
            }
            any_changed = true;
        }
        any_changed
    }

    /// Launch a previously `Queued` DAG task whose dependencies are now `Done`.
    pub(crate) async fn start_queued_task(&mut self, task_id: &str) -> Result<(), CommandError> {
        let Some(idx) = self.tasks.iter().position(|t| t.id == task_id) else {
            return Ok(());
        };
        if self.tasks[idx].status != TaskStatus::Queued {
            return Ok(());
        }
        let Some(spec) = self.tasks[idx].pending_spec.take() else {
            return Ok(());
        };
        let resolved_deps = self.tasks[idx].depends_on.clone();
        let base_cwd = PathBuf::from(&self.tasks[idx].cwd);
        let activate = spec.activate.unwrap_or(false);
        let permission_policy = self.tasks[idx].permission_policy;
        let max_verify_retries = self.tasks[idx].max_verify_retries;
        let verify_cmd = self.tasks[idx].verify_cmd.clone();

        if let Err(err) = self
            .launch_task_now(
                task_id.to_string(),
                spec,
                resolved_deps,
                base_cwd,
                activate,
                permission_policy,
                max_verify_retries,
                verify_cmd,
                Some(idx),
            )
            .await
        {
            self.tasks[idx].status = TaskStatus::Failed;
            self.tasks[idx].note = Some(clamp_text(&err.to_string(), 160));
            self.tasks[idx].updated_at = clock_now();
            self.notify_parent_if_needed(idx);
            self.schedule_dependents();
            return Err(err);
        }
        Ok(())
    }

    async fn cmd_task_orchestrate(
        &mut self,
        tasks: Vec<TaskSpec>,
        activate: bool,
    ) -> CommandResult {
        let mut created: Vec<Value> = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        for spec in tasks {
            let title = spec.title.clone();
            let effective_activate = spec.activate.unwrap_or(activate);
            match self.cmd_task_create(spec, effective_activate).await {
                Ok(value) => created.push(value),
                Err(err) => errors.push(json!({"title": title, "error": err.to_string()})),
            }
        }
        Ok(json!({
            "created": created,
            "errors": errors,
            "created_count": created.len(),
            "error_count": errors.len(),
        }))
    }

    fn cmd_task_get(&self, task_ref: &str) -> CommandResult {
        let idx = self.resolve_task(task_ref)?;
        let task = self.tasks[idx].clone();
        let tab_snapshot = task
            .tab_id
            .as_deref()
            .and_then(|tid| self.tabs.iter().position(|t| t.id == tid))
            .and_then(|ti| self.terminal_read_value(ti, false, 40).ok());
        Ok(json!({ "task": task, "tab_snapshot": tab_snapshot }))
    }

    pub(crate) fn cmd_task_send(
        &mut self,
        task_ref: &str,
        text: String,
        submit: bool,
        mode: SendMode,
    ) -> CommandResult {
        let idx = self.resolve_task(task_ref)?;
        let (task_id, title, tab_id, status) = {
            let t = &self.tasks[idx];
            (t.id.clone(), t.title.clone(), t.tab_id.clone(), t.status)
        };
        if status == TaskStatus::Cancelled {
            return Err(CommandError::new(format!(
                "task '{title}' is cancelled; start a new task instead"
            )));
        }
        let tab_id = tab_id.ok_or_else(|| {
            CommandError::new(format!(
                "task '{title}' has no open tab (it may have been closed)"
            ))
        })?;
        let tab_idx = self
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .ok_or_else(|| CommandError::new(format!("tab of task '{title}' is no longer open")))?;

        // Typing now would press Enter on a permission request or menu.
        let awaits_user = self.tab_awaits_user_choice(tab_idx);
        if awaits_user && mode == SendMode::Steer {
            return Err(CommandError::new(format!(
                "task '{title}' is showing a permission request or menu that only the user may answer; use mode `queue` to deliver afterwards"
            )));
        }

        // Decide whether to deliver now or queue. `auto` steers an idle
        // terminal / ACP session and queues while the agent is still busy.
        let deliver_now = match mode {
            SendMode::Steer => true,
            SendMode::Queue => false,
            SendMode::Auto => {
                let tab = &self.tabs[tab_idx];
                let busy = if let Some(acp) = &tab.terminal.acp {
                    acp.is_alive() && acp.is_busy()
                } else {
                    status == TaskStatus::Working
                        && tab
                            .terminal
                            .handle
                            .as_ref()
                            .map(|h| h.is_alive() && h.runtime().idle_ms() < self.cfg.queue_idle_ms)
                            .unwrap_or(false)
                };
                !busy && !awaits_user
            }
        };

        if !deliver_now {
            if self.tasks[idx].queue.len() >= 50 {
                return Err(CommandError::new(format!(
                    "queue of task '{title}' is full (50 pending prompts)"
                )));
            }
            // A queued follow-up starts a fresh turn; clear stale
            // verification/completion state from the previous turn.
            self.reset_turn(idx);
            self.tasks[idx].queue.push(text.clone());
            let queued_len = self.tasks[idx].queue.len();
            let message = format!("Queued prompt for task '{title}' ({queued_len} waiting)");
            self.log_activity("task", message, Tone::Info, Some(tab_id), Some(task_id));
            return Ok(json!({
                "task": self.tasks[idx].clone(),
                "sent": false,
                "queued": true,
                "queue_len": queued_len,
                "mode": mode.as_str(),
            }));
        }

        self.write_terminal(tab_idx, &text, submit)?;
        self.begin_turn(idx);
        let updated = self.tasks[idx].clone();
        let queue_len = updated.queue.len();
        let verb = if mode == SendMode::Steer {
            "Steered task"
        } else {
            "Sent follow-up to task"
        };
        self.log_activity(
            "task",
            format!("{verb} '{title}'"),
            Tone::Info,
            Some(tab_id),
            Some(task_id),
        );
        Ok(json!({
            "task": updated,
            "sent": true,
            "queued": false,
            "submitted": submit,
            "queue_len": queue_len,
            "mode": mode.as_str(),
        }))
    }

    fn cmd_task_interrupt(&mut self, task_ref: &str) -> CommandResult {
        let idx = self.resolve_task(task_ref)?;
        let (task_id, tab_id) = {
            let t = &self.tasks[idx];
            (t.id.clone(), t.tab_id.clone())
        };
        let tab_idx = tab_id
            .as_deref()
            .and_then(|tid| self.tabs.iter().position(|t| t.id == tid))
            .ok_or_else(|| CommandError::new(format!("task '{task_ref}' has no open tab")))?;
        if let Some(acp) = self.tabs[tab_idx].terminal.acp.clone() {
            acp.cancel();
            return Ok(json!({
                "interrupted": true,
                "runtime": "acp",
                "task_id": task_id,
                "tab_id": tab_id,
            }));
        }
        let handle = self.tabs[tab_idx]
            .terminal
            .handle
            .clone()
            .ok_or_else(|| CommandError::new("task tab has no terminal"))?;
        handle.interrupt();
        Ok(json!({ "interrupted": true, "runtime": "pty", "task_id": task_id, "tab_id": tab_id }))
    }

    /// All descendant task indices of `root_id` (children, grandchildren...).
    fn descendants_of(&self, root_id: &str) -> Vec<usize> {
        let mut out = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(root_id.to_string());
        let mut stack = vec![root_id.to_string()];
        let mut guard = self.tasks.len() + 4;
        while let Some(current) = stack.pop() {
            if guard == 0 {
                break;
            }
            guard -= 1;
            for (i, task) in self.tasks.iter().enumerate() {
                if task.parent_id.as_deref() == Some(current.as_str())
                    && visited.insert(task.id.clone())
                {
                    out.push(i);
                    stack.push(task.id.clone());
                }
            }
        }
        out
    }

    /// Stop a task and close its tab from the Deployed Tasks UI.
    pub fn stop_task_from_manager(&mut self, task_id: &str) {
        let title = self
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| task_id.to_string());
        match self.cmd_task_cancel(task_id, true, true) {
            Ok(_) => {
                self.toast(
                    format!("Stopped task '{title}' and closed its tab"),
                    Tone::Warning,
                );
                self.request_system_stats();
            }
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
        self.needs_draw = true;
    }

    fn cmd_task_cancel(&mut self, task_ref: &str, close_tab: bool, cascade: bool) -> CommandResult {
        let idx = self.resolve_task(task_ref)?;
        // Children are collected before the root so descendant tabs close first.
        // Already-finished descendants keep their result (and tab); only
        // running ones are stopped. The directly addressed task is always
        // included so its tab can still be closed.
        let mut targets: Vec<usize> = if cascade {
            self.descendants_of(&self.tasks[idx].id)
                .into_iter()
                .filter(|i| !self.tasks[*i].status.is_terminal())
                .collect()
        } else {
            Vec::new()
        };
        targets.push(idx);

        let mut cancelled_ids: Vec<String> = Vec::new();
        let mut any_tab_closed = false;
        for ti in targets {
            let is_root = ti == idx;
            if self.tasks[ti].status.is_terminal() {
                if is_root && close_tab {
                    let tab_id = self.tasks[ti].tab_id.clone();
                    if let Some(tid) = tab_id
                        && let Some(tab_idx) = self.tabs.iter().position(|t| t.id == tid)
                    {
                        self.close_tab(tab_idx)?;
                        any_tab_closed = true;
                    }
                }
                continue;
            }
            self.stop_verification(ti);
            let (task_id, title, tab_id) = {
                let now = clock_now();
                let task = &mut self.tasks[ti];
                task.status = TaskStatus::Cancelled;
                task.queue.clear();
                task.wake_notices.clear();
                task.updated_at = now;
                (task.id.clone(), task.title.clone(), task.tab_id.clone())
            };
            cancelled_ids.push(task_id.clone());
            if let Some(tid) = &tab_id
                && let Some(tab_idx) = self.tabs.iter().position(|t| t.id == *tid)
            {
                if let Some(handle) = self.tabs[tab_idx].terminal.handle.clone() {
                    handle.interrupt();
                }
                if let Some(acp) = self.tabs[tab_idx].terminal.acp.clone() {
                    acp.cancel();
                }
                if close_tab {
                    self.close_tab(tab_idx)?;
                    any_tab_closed = true;
                }
            }
            self.log_activity(
                "task",
                format!("Cancelled task '{title}'"),
                Tone::Warning,
                None,
                Some(task_id),
            );
            self.notify_parent_if_needed(ti);
        }
        self.schedule_dependents();
        self.persist_state(
            Some("task_cancelled"),
            Some(json!({"cancelled_tasks": cancelled_ids})),
        );
        Ok(json!({
            "task": self.tasks[idx].clone(),
            "cancelled": true,
            "cancelled_tasks": cancelled_ids,
            "cascaded": cancelled_ids.len().saturating_sub(1),
            "tab_closed": any_tab_closed,
        }))
    }

    fn cmd_task_set_status(
        &mut self,
        task_ref: &str,
        status: TaskStatus,
        note: Option<String>,
    ) -> CommandResult {
        let idx = self.resolve_task(task_ref)?;
        if self.tasks[idx].status == TaskStatus::Cancelled && status != TaskStatus::Cancelled {
            return Err(CommandError::new(format!(
                "task '{}' is cancelled and cannot transition to '{}'",
                self.tasks[idx].id,
                status.label()
            )));
        }
        if status == TaskStatus::Queued && self.tasks[idx].pending_spec.is_none() {
            return Err(CommandError::new(
                "cannot set an already-started task back to 'queued'",
            ));
        }
        if let Some(note_str) = &note {
            let trimmed = note_str.trim();
            self.tasks[idx].note = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.chars().take(200).collect())
            };
        }
        // Route `done` through the single verification gate so `verify_cmd` cannot be bypassed.
        if status == TaskStatus::Done && self.trigger_verify_gate_if_needed(idx) {
            self.persist_state(
                Some("task_status_verifying"),
                Some(json!({"task_id": self.tasks[idx].id, "status": "verifying"})),
            );
            return Ok(json!({
                "task": self.tasks[idx].clone(),
                "verifying": true,
            }));
        }
        // A manual transition invalidates an in-flight verification result.
        self.stop_verification(idx);
        let (task_id, title, tab_id, tone) = {
            let task = &mut self.tasks[idx];
            task.status = status;
            if !status.is_terminal() {
                // Reopened: allow another result notification when it ends again.
                task.parent_notified = false;
                task.parent_needs_input_notified = false;
            }
            task.updated_at = clock_now();
            (
                task.id.clone(),
                task.title.clone(),
                task.tab_id.clone(),
                status.tone(),
            )
        };
        self.log_activity(
            "task",
            format!("Task '{title}' → {}", status.label()),
            tone,
            tab_id,
            Some(task_id),
        );
        self.notify_parent_if_needed(idx);
        if status.is_terminal() {
            self.schedule_dependents();
        }
        self.persist_state(
            Some("task_status"),
            Some(json!({"task_id": self.tasks[idx].id, "status": status.label()})),
        );
        Ok(json!({ "task": self.tasks[idx].clone() }))
    }

    fn cmd_task_complete(
        &mut self,
        task_ref: &str,
        summary: String,
        files_changed: Vec<String>,
        verification: Option<String>,
        risks: Vec<String>,
        followups: Vec<String>,
    ) -> CommandResult {
        let summary = summary.trim().to_string();
        if summary.is_empty() {
            return Err(CommandError::new("summary must not be empty"));
        }
        let idx = self.resolve_task(task_ref)?;
        if self.tasks[idx].status == TaskStatus::Cancelled {
            return Err(CommandError::new(format!(
                "task '{}' is cancelled and cannot be completed",
                self.tasks[idx].id
            )));
        }
        let completion = TaskCompletion {
            summary: summary.clone(),
            files_changed,
            verification,
            risks,
            followups,
            completed_at: clock_now(),
        };
        let (task_id, title, tab_id, verify_cmd) = {
            let task = &mut self.tasks[idx];
            task.completion = Some(completion.clone());
            task.note = Some(clamp_text(&summary, 200));
            task.updated_at = clock_now();
            (
                task.id.clone(),
                task.title.clone(),
                task.tab_id.clone(),
                task.verify_cmd.clone(),
            )
        };

        if self.trigger_verify_gate_if_needed(idx) {
            self.persist_state(
                Some("task_complete_verifying"),
                Some(json!({"task_id": task_id, "verify_cmd": verify_cmd})),
            );
            return Ok(json!({
                "task": self.tasks[idx].clone(),
                "completion": completion,
                "verifying": true,
                "verify_cmd": verify_cmd,
            }));
        }

        self.stop_verification(idx);
        self.tasks[idx].status = TaskStatus::Done;
        self.tasks[idx].updated_at = clock_now();
        self.log_activity(
            "task",
            format!("Task completed: {title} — {}", clamp_text(&summary, 60)),
            Tone::Success,
            tab_id,
            Some(task_id.clone()),
        );
        self.notify_parent_if_needed(idx);
        self.schedule_dependents();
        self.persist_state(
            Some("task_completed"),
            Some(json!({"task_id": task_id, "summary": summary})),
        );
        Ok(json!({
            "task": self.tasks[idx].clone(),
            "completion": completion,
            "verifying": false,
        }))
    }

    async fn cmd_task_verify(
        &mut self,
        task_ref: &str,
        command_override: Option<String>,
    ) -> CommandResult {
        let idx = self.resolve_task(task_ref)?;
        if self.tasks[idx].permission_policy == PermissionPolicy::ReadOnly {
            return Err(CommandError::new(
                "read-only tasks cannot run verification commands",
            ));
        }
        if self.tasks[idx].verifying {
            let task = self.tasks[idx].clone();
            return Ok(json!({
                "task_id": task.id,
                "verifying": true,
                "already_running": true,
                "task": task,
            }));
        }
        let command = command_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.tasks[idx].verify_cmd.clone())
            .ok_or_else(|| {
                CommandError::new(
                    "no verify_cmd configured on this task; pass `command` explicitly",
                )
            })?;
        let cwd = PathBuf::from(&self.tasks[idx].cwd);
        // Manual runs do not consume the completion gate's retry budget.
        let attempts = self.tasks[idx]
            .verification
            .as_ref()
            .map(|v| v.attempts)
            .unwrap_or(0);
        let task_id = self.tasks[idx].id.clone();
        let title = self.tasks[idx].title.clone();
        let tab_id = self.tasks[idx].tab_id.clone();
        self.tasks[idx].verify_epoch = self.tasks[idx].verify_epoch.wrapping_add(1);
        let epoch = self.tasks[idx].verify_epoch;
        self.tasks[idx].verifying = true;
        self.tasks[idx].note = Some(format!("verifying ({command})..."));
        self.tasks[idx].updated_at = clock_now();
        self.spawn_verification_gate(
            task_id.clone(),
            cwd,
            command.clone(),
            attempts,
            epoch,
            false,
        );
        self.log_activity(
            "verify",
            format!("Running verification for '{title}' ({command})"),
            Tone::Info,
            tab_id,
            Some(task_id.clone()),
        );
        self.persist_state(
            Some("task_verify_started"),
            Some(json!({"task_id": task_id, "command": command, "epoch": epoch})),
        );
        Ok(json!({
            "task_id": task_id,
            "task": self.tasks[idx].clone(),
            "verifying": true,
            "command": command,
            "attempts": attempts,
            "epoch": epoch,
        }))
    }

    fn cmd_hook_event(
        &mut self,
        task_ref: Option<String>,
        tab_ref: Option<String>,
        event: String,
        message: Option<String>,
        payload: Option<Value>,
    ) -> CommandResult {
        let kind = classify_hook(&event, payload.as_ref());
        let task_idx = task_ref
            .as_deref()
            .and_then(|t| self.resolve_task(t).ok())
            .or_else(|| {
                tab_ref.as_deref().and_then(|tb| {
                    self.tasks
                        .iter()
                        .position(|t| t.tab_id.as_deref() == Some(tb))
                })
            });

        let hook_tab = task_idx
            .and_then(|i| self.tasks[i].tab_id.clone())
            .or_else(|| tab_ref.clone())
            .filter(|id| self.tabs.iter().any(|t| &t.id == id));
        if let Some(id) = hook_tab.clone()
            && kind == HookKind::TurnStarted
        {
            self.hook_tabs.insert(id);
        }
        if let Some(session) = hook_session_id(payload.as_ref())
            && let Some(idx) = task_idx
            && self.tasks[idx].acp_session_id.as_deref() != Some(session)
        {
            self.tasks[idx].acp_session_id = Some(session.to_string());
            self.persist_state(Some("agent_session"), None);
        }
        if let Some(tab) = &hook_tab
            && let Some(i) = self.tabs.iter().position(|t| &t.id == tab)
        {
            if let Some(session) = hook_session_id(payload.as_ref())
                && self.tabs[i].terminal.acp_session_id.as_deref() != Some(session)
            {
                self.tabs[i].terminal.acp_session_id = Some(session.to_string());
                self.state_dirty = true;
            }
            match kind {
                HookKind::TurnStarted => {
                    let prompt = payload.as_ref().and_then(|p| p.get("prompt"));
                    let prompt = prompt.and_then(Value::as_str).unwrap_or("");
                    self.checkpoint_before_turn(i, prompt);
                }
                HookKind::TurnEnded => self.checkpoint_after_turn(i),
                _ => {}
            }
            // The reason of a failed turn, as Claude Code names it.
            let error = payload.as_ref().and_then(|p| p.get("error"));
            if error.and_then(Value::as_str) == Some("rate_limit") {
                self.request_usage_refresh(false);
            }
        }

        if task_idx.is_none()
            && let Some(tab) = &hook_tab
        {
            let text = message.as_deref().unwrap_or("");
            match kind {
                HookKind::TurnStarted | HookKind::Working => {
                    self.clear_attention(tab);
                    self.busy_tabs.insert(tab.clone());
                }
                HookKind::TurnEnded => self.raise_attention(tab, AttentionKind::Done, text),
                HookKind::NeedsInput => self.raise_attention(tab, AttentionKind::Asks, text),
                HookKind::Info | HookKind::Ignored => {}
            }
        }

        let mut updated_task_id: Option<String> = None;
        if let Some(idx) = task_idx {
            let tid = self.tasks[idx].id.clone();
            let title = self.tasks[idx].title.clone();
            let tab_id = self.tasks[idx].tab_id.clone();
            updated_task_id = Some(tid.clone());
            match kind {
                HookKind::TurnEnded => {
                    if !self.tasks[idx].status.is_terminal() && !self.tasks[idx].verifying {
                        self.tasks[idx].status = TaskStatus::Waiting;
                        if let Some(m) = &message {
                            self.tasks[idx].note = Some(clamp_text(m, 160));
                        }
                        self.tasks[idx].updated_at = clock_now();
                        self.notify_parent_needs_input(idx, "turn ended without task_complete");
                    }
                    let now = self.tasks[idx].status.label();
                    let verifying = if self.tasks[idx].verifying {
                        " (verifying)"
                    } else {
                        ""
                    };
                    self.log_activity(
                        "hook",
                        format!("Hook '{event}' on '{title}' -> {now}{verifying}"),
                        Tone::Info,
                        tab_id,
                        Some(tid),
                    );
                }
                HookKind::NeedsInput => {
                    if !self.tasks[idx].status.is_terminal() {
                        self.tasks[idx].status = TaskStatus::Waiting;
                        let note = message.clone().unwrap_or_else(|| format!("hook: {event}"));
                        self.tasks[idx].note = Some(clamp_text(&note, 160));
                        self.tasks[idx].updated_at = clock_now();
                        self.toast(format!("{title}: {}", clamp_text(&note, 48)), Tone::Warning);
                        self.notify_parent_needs_input(idx, &clamp_text(&note, 160));
                        self.seen_status.insert(tid.clone(), TaskStatus::Waiting);
                        if let Some(tab) = &tab_id {
                            self.raise_attention(tab, AttentionKind::Asks, &note);
                        }
                    }
                    self.log_activity(
                        "hook",
                        format!(
                            "Hook '{event}' on '{title}': {}",
                            message.as_deref().unwrap_or("")
                        ),
                        Tone::Warning,
                        tab_id,
                        Some(tid),
                    );
                }
                HookKind::Ignored => {}
                HookKind::TurnStarted | HookKind::Working => {
                    let status = self.tasks[idx].status;
                    if !status.is_terminal()
                        && status != TaskStatus::Working
                        && !self.tasks[idx].verifying
                    {
                        self.resume_turn(idx);
                    }
                }
                HookKind::Info => {
                    self.log_activity(
                        "hook",
                        format!("Hook '{event}' on '{title}'"),
                        Tone::Info,
                        tab_id,
                        Some(tid),
                    );
                }
            }
        } else if hook_tab.is_none() || matches!(kind, HookKind::TurnEnded | HookKind::NeedsInput) {
            self.log_activity(
                "hook",
                format!(
                    "Hook '{event}'{}",
                    message
                        .as_deref()
                        .map(|m| format!(": {}", clamp_text(m, 80)))
                        .unwrap_or_default()
                ),
                Tone::Info,
                tab_ref,
                None,
            );
        }
        Ok(json!({
            "ok": true,
            "event": event,
            "task_id": updated_task_id,
        }))
    }

    fn cmd_permission_list(&self, pending_only: bool) -> CommandResult {
        let list: Vec<_> = self
            .permissions
            .iter()
            .filter(|p| !pending_only || p.status.is_pending())
            .cloned()
            .collect();
        Ok(json!({
            "permissions": list,
            "count": list.len(),
            "pending_count": self.permissions.iter().filter(|p| p.status.is_pending()).count(),
        }))
    }

    /// Resolve the orchestration room a task belongs to: direct binding,
    /// roster membership, or walking the parent lineage up to the room id.
    pub fn task_room_id(&self, task_id: &str) -> Option<String> {
        let task = self.tasks.iter().find(|t| t.id == task_id)?;
        if let Some(binding) = task
            .orchestration_id
            .as_deref()
            .and_then(OrchestrationBinding::parse)
        {
            return Some(binding.orch_id);
        }
        if let Some(room) = self.orchestrations.iter().find(|o| {
            o.agents
                .iter()
                .any(|a| a.task_id.as_deref() == Some(task_id))
        }) {
            return Some(room.id.clone());
        }
        let mut depth = 0usize;
        let mut cursor = task.parent_id.clone();
        while depth < 64 {
            depth += 1;
            let Some(parent) = cursor else {
                break;
            };
            if let Some(room) = self.orchestrations.iter().find(|o| o.id == parent) {
                return Some(room.id.clone());
            }
            let Some(parent_task) = self.tasks.iter().find(|t| t.id == parent) else {
                break;
            };
            if let Some(binding) = parent_task
                .orchestration_id
                .as_deref()
                .and_then(OrchestrationBinding::parse)
            {
                return Some(binding.orch_id);
            }
            if let Some(room) = self.orchestrations.iter().find(|o| {
                o.agents
                    .iter()
                    .any(|a| a.task_id.as_deref() == Some(parent.as_str()))
            }) {
                return Some(room.id.clone());
            }
            cursor = parent_task.parent_id.clone();
        }
        None
    }

    /// Send the automatic result message to a finished task's parent (once)
    /// and wake the parent task if it is open and alive.
    pub(crate) fn notify_parent_if_needed(&mut self, task_idx: usize) {
        let Some(task) = self.tasks.get(task_idx) else {
            return;
        };
        if task.parent_notified || !task.status.is_terminal() {
            return;
        }
        let Some(parent) = task
            .parent_id
            .clone()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
        else {
            // No parent: mark as handled so the sweep in `on_tick` is cheap.
            self.tasks[task_idx].parent_notified = true;
            return;
        };
        let task_id = task.id.clone();
        if parent == task_id || parent == task.title {
            self.tasks[task_idx].parent_notified = true;
            return;
        }
        let (title, status, exit_code, note, worktree, actor, tab_id, completion, verification) = (
            task.title.clone(),
            task.status,
            task.exit_code,
            task.note.clone(),
            task.worktree.clone(),
            task.agent.clone().or_else(|| {
                task.command
                    .clone()
                    .map(|c| format!("sh: {}", clamp_text(&c, 40)))
            }),
            task.tab_id.clone(),
            task.completion.clone(),
            task.verification.clone(),
        );
        // Prefer structured completion/verification; fall back to screen/transcript tail.
        let screen_tail = tab_id
            .as_deref()
            .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
            .map(|tab| {
                if tab.terminal.is_acp() {
                    tab.terminal.transcript_text(20)
                } else {
                    tab.terminal
                        .handle
                        .as_ref()
                        .map(|handle| handle.screen_text(false, 16))
                        .unwrap_or_default()
                }
            })
            .unwrap_or_default();
        let screen_tail: String = {
            let chars: Vec<char> = screen_tail.chars().collect();
            let start = chars.len().saturating_sub(1400);
            chars[start..].iter().collect::<String>()
        };

        let mut text = format!(
            "Task result from {task_id} (\"{title}\"): {}\n",
            status.label()
        );
        if let Some(actor) = &actor {
            text.push_str(&format!("actor: {actor}\n"));
        }
        if let Some(code) = exit_code {
            text.push_str(&format!("exit_code: {code}\n"));
        }
        if let Some(note) = &note {
            text.push_str(&format!("note: {note}\n"));
        }
        if let Some(wt) = &worktree {
            text.push_str(&format!("worktree: {} (branch {})\n", wt.path, wt.branch));
        }
        if let Some(comp) = &completion {
            text.push_str(&format!("summary: {}\n", comp.summary));
            if !comp.files_changed.is_empty() {
                text.push_str(&format!(
                    "files_changed: {}\n",
                    comp.files_changed.join(", ")
                ));
            }
            if let Some(v) = &comp.verification {
                text.push_str(&format!("agent_verification: {v}\n"));
            }
            if !comp.risks.is_empty() {
                text.push_str(&format!("risks: {}\n", comp.risks.join("; ")));
            }
            if !comp.followups.is_empty() {
                text.push_str(&format!("followups: {}\n", comp.followups.join("; ")));
            }
        }
        if let Some(ver) = &verification {
            text.push_str(&format!(
                "verify_gate: {} (`{}` exit {:?}, attempts {})\n",
                if ver.passed { "PASSED" } else { "FAILED" },
                ver.command,
                ver.exit_code,
                ver.attempts
            ));
        }
        if completion.is_none() && !screen_tail.trim().is_empty() {
            text.push_str("last output (tail):\n");
            text.push_str(screen_tail.trim_end());
            text.push('\n');
        }
        text.push_str(&format!(
            "Inspect with: konsol_get_state, git_diff {{ \"task\": \"{task_id}\" }}, task_get {{ \"task\": \"{task_id}\" }}."
        ));

        let message = AgentMessage {
            id: self.next_id("msg"),
            at: clock_now(),
            from: task_id.clone(),
            to: parent.clone(),
            text,
            read: false,
            read_by: Vec::new(),
        };
        self.messages.push(message);
        if self.messages.len() > 500 {
            let excess = self.messages.len() - 500;
            self.messages.drain(0..excess);
        }
        self.tasks[task_idx].parent_notified = true;
        self.log_activity(
            "task",
            format!("Result of '{title}' delivered to {parent}"),
            Tone::Info,
            None,
            Some(task_id.clone()),
        );

        // Wake the parent if it is an open, alive task — or if parent is an
        // Orchestration ID, wake any live Lead / Manager agent in that room.
        if !self.cfg.auto_wake_parent {
            return;
        }
        let target_parent_idx = if let Ok(pidx) = self.resolve_task(&parent) {
            Some(pidx)
        } else {
            self.orchestrations
                .iter()
                .find(|o| o.id == parent)
                .and_then(|orch| {
                    orch.agents.iter().find_map(|m| {
                        if m.assignment.is_lead_like() {
                            m.task_id
                                .as_deref()
                                .and_then(|tid| self.tasks.iter().position(|t| t.id == tid))
                        } else {
                            None
                        }
                    })
                })
        };
        let Some(parent_idx) = target_parent_idx else {
            return;
        };
        if parent_idx == task_idx {
            return;
        }
        if self.tasks[parent_idx].status.is_terminal() {
            return;
        }
        let Some(parent_tab_id) = self.tasks[parent_idx].tab_id.clone() else {
            return;
        };
        let parent_alive = self
            .tabs
            .iter()
            .find(|t| t.id == parent_tab_id)
            .is_some_and(|t| t.terminal.is_alive());
        if !parent_alive {
            return;
        }
        let parent_title = self.tasks[parent_idx].title.clone();
        let wake = format!(
            "[konsol] Child task {task_id} (\"{title}\") finished: {}. Read its result with message_inbox {{ \"task\": \"{parent}\" }} and review changes with git_diff {{ \"task\": \"{task_id}\" }}.",
            status.label()
        );
        self.tasks[parent_idx].wake_notices.push(wake);
        self.tasks[parent_idx].updated_at = clock_now();
        self.log_activity(
            "task",
            format!("Wake prompt queued for parent '{parent_title}'"),
            Tone::Info,
            None,
            Some(self.tasks[parent_idx].id.clone()),
        );
    }

    /// Notify the parent once per waiting episode when a child needs input
    /// (permission approval, trust/login prompt, idle with no task_complete, ...).
    pub(crate) fn notify_parent_needs_input(&mut self, task_idx: usize, reason: &str) {
        let Some(task) = self.tasks.get(task_idx) else {
            return;
        };
        if task.status.is_terminal() || task.verifying || task.parent_needs_input_notified {
            return;
        }
        let Some(parent) = task
            .parent_id
            .clone()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
        else {
            return;
        };
        let task_id = task.id.clone();
        let title = task.title.clone();
        let status = task.status;
        if parent == task_id || parent == title {
            return;
        }
        self.tasks[task_idx].parent_needs_input_notified = true;
        let text = format!(
            "Task {task_id} (\"{title}\") needs attention ({reason}). Status: {}. Inspect with task_get {{ \"task\": \"{task_id}\" }}.",
            status.label()
        );
        let msg_id = self.next_id("msg");
        self.messages.push(AgentMessage {
            id: msg_id,
            at: clock_now(),
            from: task_id.clone(),
            to: parent.clone(),
            text,
            read: false,
            read_by: Vec::new(),
        });
        if self.messages.len() > 500 {
            let excess = self.messages.len() - 500;
            self.messages.drain(0..excess);
        }
        self.log_activity(
            "task",
            format!("Needs-input notice for '{title}' delivered to {parent}"),
            Tone::Warning,
            None,
            Some(task_id.clone()),
        );
        if !self.cfg.auto_wake_parent {
            return;
        }
        let target_parent_idx = if let Ok(pidx) = self.resolve_task(&parent) {
            Some(pidx)
        } else {
            self.orchestrations
                .iter()
                .find(|o| o.id == parent)
                .and_then(|orch| {
                    orch.agents.iter().find_map(|m| {
                        if m.assignment.is_lead_like() {
                            m.task_id
                                .as_deref()
                                .and_then(|tid| self.tasks.iter().position(|t| t.id == tid))
                        } else {
                            None
                        }
                    })
                })
        };
        let Some(parent_idx) = target_parent_idx else {
            return;
        };
        if parent_idx == task_idx || self.tasks[parent_idx].status.is_terminal() {
            return;
        }
        let Some(parent_tab_id) = self.tasks[parent_idx].tab_id.clone() else {
            return;
        };
        let parent_alive = self
            .tabs
            .iter()
            .find(|t| t.id == parent_tab_id)
            .is_some_and(|t| t.terminal.is_alive());
        if !parent_alive {
            return;
        }
        let parent_title = self.tasks[parent_idx].title.clone();
        let wake = format!(
            "[konsol] Child task {task_id} (\"{title}\") needs your attention: {reason}. Inspect it with task_get {{ \"task\": \"{task_id}\" }}. Answer questions with task_send; permission, login and trust prompts can only be answered by the user."
        );
        self.tasks[parent_idx].wake_notices.push(wake);
        self.tasks[parent_idx].updated_at = clock_now();
        self.log_activity(
            "task",
            format!("Needs-input wake queued for parent '{parent_title}'"),
            Tone::Warning,
            None,
            Some(self.tasks[parent_idx].id.clone()),
        );
    }

    // ------------------------------------------------------------------
    // Agent messages
    // ------------------------------------------------------------------

    async fn cmd_orchestration_start_agent(
        &mut self,
        orch_id: Option<String>,
        agent: Option<String>,
        caller_task: Option<&str>,
    ) -> CommandResult {
        let mut room_id = orch_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(caller) = caller_task {
            // Locate the caller's room from the roster binding, falling back to
            // the task's orchestration binding (legacy/parallel tasks).
            let membership = self.orchestrations.iter().find_map(|o| {
                o.agents
                    .iter()
                    .find(|a| a.task_id.as_deref() == Some(caller))
                    .map(|a| (o.id.clone(), a.assignment.clone()))
            });
            let binding_room = self
                .tasks
                .iter()
                .find(|t| t.id == caller)
                .and_then(|t| t.orchestration_id.as_deref())
                .and_then(OrchestrationBinding::parse)
                .map(|b| b.orch_id);
            let (caller_room, caller_is_lead) = match membership {
                Some((id, role)) => (Some(id), role.is_lead_like()),
                None => (binding_room, false),
            };
            let Some(caller_room) = caller_room else {
                return Err(CommandError::new(
                    "caller is not part of an orchestration room; only a room's Lead / Manager can start roster agents",
                ));
            };
            if !caller_is_lead {
                return Err(CommandError::new(
                    "unauthorized: only the Lead / Manager agent of a room can start its roster agents",
                ));
            }
            if let Some(req) = &room_id
                && req != &caller_room
            {
                return Err(CommandError::new(format!(
                    "unauthorized: caller belongs to room '{caller_room}', not '{req}'"
                )));
            }
            room_id = Some(caller_room);
        }
        let Some(room_id) = room_id.or_else(|| self.active_orchestration.clone()) else {
            return Err(CommandError::new(
                "orch_id is required (no active orchestration room to infer it from)",
            ));
        };
        let Some(orch) = self.orchestrations.iter().find(|o| o.id == room_id) else {
            return Err(CommandError::new(format!(
                "orchestration '{room_id}' not found"
            )));
        };
        let room_name = orch.name.clone();
        let caller_member_id = caller_task.and_then(|c| {
            orch.agents
                .iter()
                .find(|a| a.task_id.as_deref() == Some(c))
                .map(|a| a.id.clone())
        });
        // Snapshot roster candidates excluding the caller itself:
        // (agent_id, agent preset, role title, task_id, tab_id, running).
        type RosterCandidate = (String, String, String, Option<String>, Option<String>, bool);
        let candidates: Vec<RosterCandidate> = orch
            .agents
            .iter()
            .filter(|a| Some(&a.id) != caller_member_id.as_ref())
            .map(|a| {
                let live_tab = a
                    .tab_id
                    .as_deref()
                    .and_then(|tid| self.tabs.iter().find(|t| t.id == tid))
                    .is_some_and(|t| t.terminal.is_alive());
                let status = a
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
                    .map(|t| t.status);
                let running = status == Some(TaskStatus::Queued)
                    || (live_tab && status.is_none_or(|st| !st.is_terminal()));
                (
                    a.id.clone(),
                    a.agent.clone(),
                    a.assignment.title().to_string(),
                    a.task_id.clone(),
                    a.tab_id.clone(),
                    running,
                )
            })
            .collect();
        let requested = agent
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let targets = if let Some(q) = requested {
            if q == "*" {
                candidates.clone()
            } else {
                let exact: Vec<_> = candidates
                    .iter()
                    .filter(|c| c.0.eq_ignore_ascii_case(&q) || c.3.as_deref() == Some(q.as_str()))
                    .cloned()
                    .collect();
                let matched = if !exact.is_empty() {
                    exact
                } else {
                    let low = q.to_ascii_lowercase();
                    candidates
                        .iter()
                        .filter(|c| {
                            c.1.eq_ignore_ascii_case(&q)
                                || c.2.to_ascii_lowercase() == low
                                || c.2.to_ascii_lowercase().starts_with(&low)
                        })
                        .cloned()
                        .collect()
                };
                if matched.is_empty() {
                    let roster = candidates
                        .iter()
                        .map(|c| format!("{} ({} · {})", c.0, c.1, c.2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(CommandError::new(format!(
                        "no other roster agent matches '{q}' in room '{room_name}' (roster: {roster})"
                    )));
                }
                if matched.len() > 1 {
                    let labels = matched
                        .iter()
                        .map(|c| format!("{} ({} · {})", c.0, c.1, c.2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(CommandError::new(format!(
                        "agent '{q}' is ambiguous in room '{room_name}': {labels}; pass an agent id"
                    )));
                }
                matched
            }
        } else {
            candidates.clone()
        };
        if targets.is_empty() {
            return Err(CommandError::new(format!(
                "room '{room_name}' has no other roster agents to start"
            )));
        }
        let mut already_running: Vec<Value> = Vec::new();
        let mut to_start: Vec<(String, String, String)> = Vec::new();
        for (aid, agent_name, role, task_id, tab_id, running) in &targets {
            if *running {
                let status = task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
                    .map(|t| t.status.label())
                    .unwrap_or("running");
                already_running.push(json!({
                    "agent_id": aid,
                    "agent": agent_name,
                    "role": role,
                    "task_id": task_id,
                    "tab_id": tab_id,
                    "status": status,
                }));
                continue;
            }
            // A stopped member may still have an alive tab (e.g. cancelled or
            // finished conversation). Close it so the member relaunches fresh.
            if let Some(tid) = tab_id.as_deref()
                && let Some(ti) = self.tabs.iter().position(|t| t.id == tid)
            {
                let _ = self.close_tab(ti);
                if let Some(member) = self
                    .orchestrations
                    .iter_mut()
                    .find(|o| o.id == room_id)
                    .and_then(|o| o.agents.iter_mut().find(|a| a.id == *aid))
                {
                    member.tab_id = None;
                }
            }
            to_start.push((aid.clone(), agent_name.clone(), role.clone()));
        }
        let mut started: Vec<Value> = Vec::new();
        let mut queued: Vec<Value> = Vec::new();
        let mut failed: Vec<Value> = Vec::new();
        for (aid, agent_name, role) in &to_start {
            let old_task_id = self
                .orchestrations
                .iter()
                .find(|o| o.id == room_id)
                .and_then(|o| o.agents.iter().find(|a| a.id == *aid))
                .and_then(|a| a.task_id.clone());
            let before = self.pending_commands.len();
            self.start_or_open_orch_agent(&room_id, aid, false);
            let pending = if self.pending_commands.len() > before {
                self.pending_commands.split_off(before)
            } else {
                Vec::new()
            };
            if pending.is_empty() {
                failed.push(json!({
                    "agent_id": aid,
                    "agent": agent_name,
                    "role": role,
                    "error": "agent could not be launched (workspace missing or already running)",
                }));
                continue;
            }
            let mut cmd_err: Option<String> = None;
            for cmd in pending {
                if let Err(err) = self.execute_command(cmd).await {
                    cmd_err = Some(err.to_string());
                }
            }
            let member = self
                .orchestrations
                .iter()
                .find(|o| o.id == room_id)
                .and_then(|o| o.agents.iter().find(|a| a.id == *aid))
                .cloned();
            let new_task_id = member.as_ref().and_then(|m| m.task_id.clone());
            let launched = cmd_err.is_none()
                && new_task_id.is_some()
                && new_task_id != old_task_id
                && new_task_id
                    .as_deref()
                    .is_some_and(|tid| self.tasks.iter().any(|t| t.id == tid));
            if launched && let Some(member) = member {
                let status = member
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|t| t.id == tid))
                    .map(|t| t.status)
                    .unwrap_or(TaskStatus::Starting);
                let entry = json!({
                    "agent_id": member.id,
                    "agent": member.agent,
                    "role": member.assignment.title(),
                    "task_id": member.task_id,
                    "tab_id": member.tab_id,
                    "status": status.label(),
                });
                if status == TaskStatus::Queued {
                    queued.push(entry);
                } else {
                    started.push(entry);
                }
            } else {
                failed.push(json!({
                    "agent_id": aid,
                    "agent": agent_name,
                    "role": role,
                    "error": cmd_err.unwrap_or_else(|| "agent did not start (workspace missing or unchanged task)".to_string()),
                }));
            }
        }
        if started.is_empty() && queued.is_empty() && !failed.is_empty() {
            let detail = failed
                .iter()
                .filter_map(|f| f.get("error").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("; ");
            self.toast(
                format!(
                    "Failed to start {} roster agent(s) in '{room_name}'",
                    failed.len()
                ),
                Tone::Danger,
            );
            return Err(CommandError::new(format!(
                "failed to start {} roster agent(s) in room '{room_name}': {detail}",
                failed.len()
            )));
        }
        let note = if to_start.is_empty() {
            "All requested agents are already running".to_string()
        } else if failed.is_empty() {
            format!(
                "Started {} agent(s) in room '{}'; they are live in the room overview and Agent Comms",
                started.len(),
                room_name
            )
        } else {
            format!(
                "Started {} agent(s) in room '{}'; {} failed",
                started.len(),
                room_name,
                failed.len()
            )
        };
        let note = if queued.is_empty() {
            note
        } else {
            format!(
                "{note}. {} agent(s) are queued and start automatically when a slot frees up; do not start them again",
                queued.len()
            )
        };
        self.toast(
            if to_start.is_empty() {
                format!("All requested agents in '{room_name}' are already running")
            } else if failed.is_empty() {
                format!("Started {} roster agent(s) in '{room_name}'", started.len())
            } else {
                format!(
                    "Started {} agent(s), {} failed in '{room_name}'",
                    started.len(),
                    failed.len()
                )
            },
            if to_start.is_empty() {
                Tone::Info
            } else if failed.is_empty() {
                Tone::Success
            } else {
                Tone::Warning
            },
        );
        self.persist_state(None, None);
        Ok(json!({
            "orch_id": room_id,
            "room": room_name,
            "started": started,
            "queued": queued,
            "already_running": already_running,
            "failed": failed,
            "note": note,
        }))
    }

    pub(crate) fn cmd_message_send(
        &mut self,
        from: Option<String>,
        to: String,
        message: String,
        deliver: bool,
    ) -> CommandResult {
        let mut to = to.trim().to_string();
        if to.is_empty() {
            return Err(CommandError::new("to must not be empty"));
        }
        if message.trim().is_empty() {
            return Err(CommandError::new("message must not be empty"));
        }
        if message.chars().count() > 20_000 {
            return Err(CommandError::new(
                "message is too long (max 20000 characters)",
            ));
        }
        let from = from
            .map(|f| f.trim().to_string())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| "unknown".to_string());

        // Smart teammate resolution: if `from` belongs to an orchestration and
        // `to` names a teammate by agent CLI ("claude", "opencode") or role title
        // ("Research", "Implementation", "Lead"), resolve it to that teammate's task_id.
        if to != "*"
            && to != "orchestrator"
            && self.resolve_task(&to).is_err()
            && !self.orchestrations.iter().any(|o| o.id == to)
        {
            let from_is_operator = from == "you" || from == "user" || from == "orchestrator";
            let sender_orch = self.task_room_id(&from).or_else(|| {
                if from_is_operator {
                    self.active_orchestration.clone()
                } else {
                    None
                }
            });
            if let Some(oid) = sender_orch
                && let Some(orch) = self.orchestrations.iter().find(|o| o.id == oid)
            {
                let low = to.to_ascii_lowercase();
                if let Some(tid) = orch.agents.iter().find_map(|m| {
                    let matches_agent = m.agent.eq_ignore_ascii_case(&to);
                    let role_low = m.assignment.title().to_ascii_lowercase();
                    let matches_role =
                        role_low == low || (low.len() >= 3 && role_low.starts_with(&low));
                    if (matches_agent || matches_role)
                        && m.task_id.as_deref() != Some(from.as_str())
                    {
                        m.task_id.clone()
                    } else {
                        None
                    }
                }) {
                    to = tid;
                }
            }
        }

        // Resolve delivery target(s) before mutating state.
        let is_orch_broadcast = self.orchestrations.iter().any(|o| o.id == to);
        let from_is_user = from == "you" || from == "user";
        let mut deliver_targets: Vec<(usize, Option<usize>)> = Vec::new();
        if deliver {
            if to == "*" {
                return Err(CommandError::new(
                    "deliver=true requires a concrete recipient or orchestration id, not '*'",
                ));
            }
            if is_orch_broadcast {
                // Broadcast reaches the whole room closure: roster members AND
                // dynamically delegated tasks (Lead's delegate_task children,
                // grandchildren, ...), as long as their tab/agent is alive.
                for (tid, _depth) in self.room_task_closure(&to) {
                    if tid == from {
                        continue;
                    }
                    let Some(task_idx) = self.tasks.iter().position(|t| t.id == tid) else {
                        continue;
                    };
                    let status = self.tasks[task_idx].status;
                    if status == TaskStatus::Cancelled {
                        continue;
                    }
                    // Agent broadcasts should only reach live team members;
                    // explicit user broadcasts may wake finished teammates.
                    if !from_is_user && status.is_terminal() {
                        continue;
                    }
                    let Some(tab_id) = self.tasks[task_idx].tab_id.as_deref() else {
                        continue;
                    };
                    let Some(tab_idx) = self.tabs.iter().position(|t| t.id == tab_id) else {
                        continue;
                    };
                    if self.tabs[tab_idx].terminal.is_alive() {
                        deliver_targets.push((tab_idx, Some(task_idx)));
                    }
                }
            } else {
                match self.resolve_task(&to) {
                    Ok(task_idx) => {
                        if self.tasks[task_idx].status == TaskStatus::Cancelled {
                            return Err(CommandError::new(format!(
                                "recipient task '{to}' is cancelled and cannot receive messages"
                            )));
                        }
                        let tab_id = self.tasks[task_idx].tab_id.clone();
                        let tab_id = tab_id.ok_or_else(|| {
                            CommandError::new(format!("recipient '{to}' has no open tab"))
                        })?;
                        let tab_idx =
                            self.tabs
                                .iter()
                                .position(|t| t.id == tab_id)
                                .ok_or_else(|| {
                                    CommandError::new(format!(
                                        "tab of recipient '{to}' is no longer open"
                                    ))
                                })?;
                        deliver_targets.push((tab_idx, Some(task_idx)));
                    }
                    Err(_) => {
                        let tab_idx = self.resolve_tab(Some(&to))?;
                        deliver_targets.push((tab_idx, None));
                    }
                }
            }
        }

        // Refuse before storing anything, so a retry does not duplicate it.
        if !is_orch_broadcast && let Some(&(tab_idx, task_idx)) = deliver_targets.first() {
            let terminal = &self.tabs[tab_idx].terminal;
            if !terminal.is_alive() {
                return Err(CommandError::new(format!(
                    "terminal of recipient '{to}' has exited"
                )));
            }
            if terminal.is_bare_shell() {
                return Err(CommandError::new(format!(
                    "'{to}' is a plain shell and would run the message as a command; send it without `deliver`, or use task_send / terminal_send to run a command"
                )));
            }
            if task_idx.is_none() && self.tab_awaits_user_choice(tab_idx) {
                return Err(CommandError::new(format!(
                    "'{to}' is showing a permission request or menu; answer it first"
                )));
            }
        }

        let record = AgentMessage {
            id: self.next_id("msg"),
            at: clock_now(),
            from: from.clone(),
            to: to.clone(),
            text: message.clone(),
            read: false,
            read_by: Vec::new(),
        };
        self.messages.push(record.clone());
        if self.messages.len() > 500 {
            let excess = self.messages.len() - 500;
            self.messages.drain(0..excess);
        }
        let mut delivered_count = 0usize;
        let delivered_text = format!("[konsol message from {from}] {message}");
        for (tab_idx, task_idx) in deliver_targets {
            let awaits_user = self.tab_awaits_user_choice(tab_idx);
            if self.tabs[tab_idx].terminal.is_bare_shell() {
                continue;
            }
            let Some(ti) = task_idx else {
                self.write_terminal(tab_idx, &delivered_text, true)?;
                delivered_count += 1;
                continue;
            };
            // A teammate's message must not throw away a report that is being
            // verified. It is delivered if the gate fails, else stays in the inbox.
            if self.tasks[ti].verifying && !from_is_user {
                self.tasks[ti].wake_notices.push(delivered_text.clone());
                delivered_count += 1;
                continue;
            }
            // Queue while the agent is busy (ACP turns cannot be steered, and
            // broadcasts must not garble output) or while a menu is open.
            let terminal = &self.tabs[tab_idx].terminal;
            let busy = terminal.is_busy() && (is_orch_broadcast || terminal.is_acp());
            if busy || awaits_user {
                if self.tasks[ti].queue.len() < 50 {
                    self.tasks[ti].queue.push(delivered_text.clone());
                    delivered_count += 1;
                }
                continue;
            }
            match self.write_terminal(tab_idx, &delivered_text, true) {
                Ok(()) => delivered_count += 1,
                Err(_) if is_orch_broadcast => continue,
                Err(err) => return Err(err),
            }
            // A message delivered to a finished-but-alive agent starts a new turn
            // for it: reopen the task so completion/deps/wake work again.
            if self.tasks[ti].status != TaskStatus::Cancelled {
                self.begin_turn(ti);
            }
        }
        // Undelivered direct messages still wake a related, unfinished agent so a
        // waiting Lead notices child questions. Finished tasks stay finished.
        if !deliver
            && to != "*"
            && to != "orchestrator"
            && let Ok(ti) = self.resolve_task(&to)
            && self.tasks[ti].id != from
            && !self.tasks[ti].status.is_terminal()
            && self.is_non_shell_agent(self.tasks[ti].agent.as_deref())
            && (self.resolve_task(&from).is_err()
                || self.may_message_task(&from, &self.tasks[ti].id))
        {
            let recipient_id = self.tasks[ti].id.clone();
            let notice = format!(
                "[konsol] New message from {from}. Check message_inbox for \"{recipient_id}\" and respond if needed."
            );
            if !self.tasks[ti].wake_notices.contains(&notice) {
                self.tasks[ti].wake_notices.push(notice);
                self.tasks[ti].updated_at = clock_now();
                self.log_activity(
                    "message",
                    format!("Inbox wake queued for {recipient_id} from {from}"),
                    Tone::Info,
                    None,
                    Some(recipient_id),
                );
            }
        }
        let delivered = delivered_count > 0;
        let preview = clamp_text(&message, 80);
        self.log_activity(
            "message",
            format!("{from} → {to}: {preview}"),
            Tone::Info,
            None,
            None,
        );
        if to != "*" && to != "orchestrator" {
            self.toast(format!("Message {from} → {to}"), Tone::Info);
        }
        self.persist_state(
            Some("message_sent"),
            Some(json!({"id": record.id, "from": from, "to": to, "delivered": delivered})),
        );
        Ok(json!({
            "message": record,
            "delivered": delivered,
            "delivered_count": delivered_count,
        }))
    }

    fn cmd_message_inbox(
        &mut self,
        task: &str,
        unread_only: bool,
        mark_read: bool,
    ) -> CommandResult {
        let task = task.trim().to_string();
        if task.is_empty() {
            return Err(CommandError::new("task must not be empty"));
        }
        let caller_orch_id = self.task_room_id(&task);
        let mut out: Vec<AgentMessage> = Vec::new();
        for message in self.messages.iter_mut() {
            let is_orch_channel =
                caller_orch_id.as_deref() == Some(message.to.as_str()) && message.from != task;
            let is_broadcast = message.to == "*" || is_orch_channel;
            let addressed = message.to == task || is_broadcast;
            if !addressed {
                continue;
            }
            if unread_only && message.is_read_by(&task, is_broadcast) {
                continue;
            }
            if mark_read {
                if !message.read_by.iter().any(|r| r == &task) {
                    message.read_by.push(task.clone());
                }
                if !is_broadcast {
                    message.read = true;
                }
            }
            out.push(message.clone());
        }
        Ok(json!({
            "task": task,
            "messages": out,
            "count": out.len(),
        }))
    }

    // ------------------------------------------------------------------
    // Worktrees & git
    // ------------------------------------------------------------------

    async fn cmd_worktree_create(
        &mut self,
        repo: Option<String>,
        name: String,
        base: Option<String>,
    ) -> CommandResult {
        let repo_dir = self.resolve_cwd(repo.as_deref())?;
        let repo_root = worktree::repo_root(&repo_dir)
            .await
            .map_err(|e| CommandError::new(e.to_string()))?;
        let record = self
            .create_worktree_impl(&repo_root, &name, base.as_deref(), None, true)
            .await?;
        Ok(json!({
            "id": record.id,
            "worktree": record,
            "path": record.path,
            "branch": record.branch,
            "base": record.base.clone().unwrap_or_else(|| "HEAD".to_string()),
        }))
    }

    async fn cmd_worktree_list(&self, repo: Option<String>) -> CommandResult {
        let filter = match repo.as_deref() {
            None => None,
            Some(raw) => {
                let dir = self.resolve_cwd(Some(raw))?;
                let root = worktree::repo_root(&dir)
                    .await
                    .map_err(|e| CommandError::new(e.to_string()))?;
                Some(root.to_string_lossy().into_owned())
            }
        };
        let list: Vec<WorktreeRecord> = self
            .worktrees
            .iter()
            .filter(|w| {
                filter
                    .as_deref()
                    .is_none_or(|repo_root| w.repo == repo_root)
            })
            .cloned()
            .collect();
        Ok(json!({ "worktrees": list, "count": list.len() }))
    }

    async fn cmd_worktree_remove(
        &mut self,
        path: String,
        force: bool,
        delete_branch: bool,
    ) -> CommandResult {
        let raw = path.trim();
        let expanded = expand_tilde(raw);
        let expanded_str = expanded.to_string_lossy().to_string();
        let record = self
            .worktrees
            .iter()
            .find(|w| w.path == raw || w.path == expanded_str || Path::new(&w.path) == expanded)
            .cloned()
            .ok_or_else(|| {
                CommandError::new(format!(
                    "unknown konsol worktree '{path}' (see worktree_list)"
                ))
            })?;
        let repo = PathBuf::from(&record.repo);
        worktree::remove_worktree(&repo, Path::new(&record.path), force)
            .await
            .map_err(|e| CommandError::new(e.to_string()))?;
        let mut branch_deleted = false;
        let mut warning: Option<String> = None;
        let merged = self
            .tasks
            .iter()
            .filter_map(|t| t.worktree.as_ref())
            .filter(|wt| wt.path == record.path)
            .find_map(|wt| wt.merged_sha.clone());
        let tip = worktree::rev_parse(&repo, &format!("refs/heads/{}", record.branch)).await;
        let squashed = match &merged {
            Some(sha) => worktree::work_is_in(&repo, &record.branch, sha).await,
            None => false,
        };
        let disposable =
            tip.is_err() || squashed || worktree::branch_is_contained(&repo, &record.branch).await;
        if delete_branch && !disposable {
            warning = Some(format!(
                "kept branch '{0}': it has commits that are on no other branch. Merge it, or delete it yourself with `git branch -D {0}`",
                record.branch
            ));
        } else if delete_branch {
            match worktree::delete_branch(&repo, &record.branch).await {
                Ok(()) => branch_deleted = true,
                Err(err) => warning = Some(err.to_string()),
            }
        }
        self.worktrees.retain(|w| w.id != record.id);
        for task in self.tasks.iter_mut() {
            if task
                .worktree
                .as_ref()
                .is_some_and(|wt| wt.path == record.path)
            {
                if !task.status.is_terminal() {
                    task.status = TaskStatus::Cancelled;
                }
                task.note = Some("worktree removed".to_string());
                task.updated_at = clock_now();
            }
        }
        let message = format!(
            "Removed worktree {} ({})",
            display_path(Path::new(&record.path)),
            record.branch
        );
        self.log_activity(
            "worktree",
            message,
            Tone::Muted,
            None,
            record.task_id.clone(),
        );
        let mut out = json!({
            "removed": record,
            "branch_deleted": branch_deleted,
        });
        if let Some(warning) = warning {
            out["warning"] = json!(warning);
        }
        self.persist_state(
            Some("worktree_removed"),
            Some(json!({"path": record.path, "branch": record.branch})),
        );
        Ok(out)
    }

    async fn cmd_worktree_merge(
        &mut self,
        path: Option<String>,
        task_ref: Option<String>,
        target_branch: Option<String>,
        squash: bool,
        message: Option<String>,
        remove_after: bool,
    ) -> CommandResult {
        let record = if let Some(tref) = task_ref.as_deref() {
            let tidx = self.resolve_task(tref)?;
            let wt = self.tasks[tidx].worktree.clone().ok_or_else(|| {
                CommandError::new(format!("task '{tref}' does not have an isolated worktree"))
            })?;
            self.worktrees
                .iter()
                .find(|w| w.path == wt.path || w.branch == wt.branch)
                .cloned()
                .ok_or_else(|| {
                    CommandError::new(format!(
                        "worktree record for '{}' not found in worktree_list",
                        wt.path
                    ))
                })?
        } else if let Some(raw_path) = path.as_deref() {
            let raw = raw_path.trim();
            let expanded = expand_tilde(raw);
            let expanded_str = expanded.to_string_lossy().to_string();
            self.worktrees
                .iter()
                .find(|w| w.path == raw || w.path == expanded_str || Path::new(&w.path) == expanded)
                .cloned()
                .ok_or_else(|| {
                    CommandError::new(format!(
                        "unknown konsol worktree '{raw_path}' (see worktree_list)"
                    ))
                })?
        } else {
            return Err(CommandError::new(
                "worktree_merge requires either `task` or `path`",
            ));
        };

        let plan = self
            .plan_merge(record, target_branch, squash, message, remove_after)
            .await?;
        // Over MCP the merge (and its verification) runs in the background and
        // answers later; in-process callers simply await it.
        if let Some(reply) = self.deferred_reply.take() {
            self.merge_seq += 1;
            let id = self.merge_seq;
            let signal_tx = self.signal_tx.clone();
            let job = plan.clone();
            self.pending_merges.insert(id, PendingMerge { plan, reply });
            tokio::spawn(async move {
                let result = run_merge(&job).await;
                let _ = signal_tx.send(AppSignal::MergeFinished { id, result });
            });
            return Ok(Value::Null);
        }
        let result = run_merge(&plan).await;
        self.finish_merge(plan, result).await
    }

    pub(crate) async fn finish_pending_merge(
        &mut self,
        id: u64,
        result: Result<MergeResult, String>,
    ) {
        if let Some(PendingMerge { plan, reply }) = self.pending_merges.remove(&id) {
            let outcome = self.finish_merge(plan, result).await;
            let _ = reply.send(outcome);
        }
    }

    async fn plan_merge(
        &self,
        record: WorktreeRecord,
        target_branch: Option<String>,
        squash: bool,
        message: Option<String>,
        remove_after: bool,
    ) -> Result<MergePlan, CommandError> {
        let err = |e: anyhow::Error| CommandError::new(e.to_string());
        // Ensure the worktree itself has no uncommitted changes that would be lost.
        let wt_dirty = worktree::status_porcelain(Path::new(&record.path))
            .await
            .map_err(|e| CommandError::new(e.to_string()))?;
        if !wt_dirty.trim().is_empty() {
            return Err(CommandError::new(format!(
                "worktree '{}' has uncommitted changes; commit them in the worktree before merging",
                record.path
            )));
        }

        let repo = PathBuf::from(&record.repo);
        let target = match target_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(target) => target.to_string(),
            None => worktree::current_branch(&repo).await.map_err(err)?,
        };
        if target == record.branch {
            return Err(CommandError::new(format!(
                "source and target branch are both '{target}'"
            )));
        }
        if let Some(dir) = worktree::checkout_of_branch(&repo, &target)
            .await
            .map_err(err)?
            && !worktree::status_porcelain(&dir)
                .await
                .map_err(err)?
                .trim()
                .is_empty()
        {
            return Err(CommandError::new(format!(
                "target checkout '{}' has uncommitted changes; commit or stash them before merging",
                dir.display()
            )));
        }
        let target_before = worktree::branch_tip(&repo, &target).await.map_err(err)?;
        let verify_cmd = record.task_id.as_deref().and_then(|tid| {
            self.tasks.iter().find(|t| t.id == tid).and_then(|task| {
                if task.permission_policy == PermissionPolicy::ReadOnly {
                    None
                } else {
                    task.verify_cmd
                        .as_deref()
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                }
            })
        });
        let message = message
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| format!("Merge branch '{}' into {target}", record.branch));
        Ok(MergePlan {
            env: self.project_env_for(Path::new(&record.repo)),
            record,
            target,
            target_before,
            squash,
            message,
            verify_cmd,
            verify_timeout: Duration::from_secs(self.cfg.verify_timeout_secs.max(1)),
            shell: self.cfg.shell(),
            temp_root: self.cfg.worktree_root(),
            remove_after,
        })
    }

    async fn finish_merge(
        &mut self,
        plan: MergePlan,
        result: Result<MergeResult, String>,
    ) -> CommandResult {
        let MergePlan {
            record,
            target,
            squash,
            remove_after,
            ..
        } = plan;
        let result = result.map_err(|e| {
            self.log_activity(
                "worktree",
                format!(
                    "Merge of {} into {target} failed: {}",
                    record.branch,
                    clamp_text(&e, 120)
                ),
                Tone::Danger,
                None,
                record.task_id.clone(),
            );
            CommandError::new(e)
        })?;
        for task in &mut self.tasks {
            if let Some(wt) = &mut task.worktree
                && wt.path == record.path
            {
                wt.merged_sha = Some(result.sha.clone());
            }
        }

        let mut removed = false;
        let mut cleanup_warning: Option<String> = None;
        if remove_after {
            match self
                .cmd_worktree_remove(record.path.clone(), false, true)
                .await
            {
                Ok(_) => removed = true,
                Err(err) => cleanup_warning = Some(err.to_string()),
            }
        }

        self.log_activity(
            "worktree",
            format!("Merged {} -> {} ({})", record.branch, target, result.sha),
            Tone::Success,
            None,
            record.task_id.clone(),
        );
        self.persist_state(
            Some("worktree_merged"),
            Some(json!({
                "source_branch": record.branch,
                "target_branch": target,
                "commit_sha": result.sha,
                "squash": squash,
                "removed": removed,
            })),
        );

        let mut out = json!({
            "merged": true,
            "source_branch": record.branch,
            "target_branch": target,
            "squash": squash,
            "commit_sha": result.sha,
            "summary": result.summary,
            "removed": removed,
            "merge_verification": result.verification,
        });
        if let Some(w) = cleanup_warning {
            out["cleanup_warning"] = json!(w);
        }
        Ok(out)
    }

    async fn cmd_git_diff(
        &self,
        path: Option<String>,
        task_ref: Option<String>,
        max_chars: usize,
    ) -> CommandResult {
        let (dir, base_sha): (PathBuf, Option<String>) = if let Some(task_ref) = task_ref.as_deref()
        {
            let idx = self.resolve_task(task_ref)?;
            let task = &self.tasks[idx];
            let p = task
                .worktree
                .as_ref()
                .map(|w| PathBuf::from(&w.path))
                .unwrap_or_else(|| PathBuf::from(&task.cwd));
            let base = task
                .worktree
                .as_ref()
                .and_then(|w| w.base_sha.clone())
                .or_else(|| {
                    self.worktrees
                        .iter()
                        .find(|w| w.path == p.to_string_lossy())
                        .and_then(|w| w.base_sha.clone())
                });
            if !p.exists() {
                return Err(CommandError::new(format!(
                    "task's worktree directory no longer exists: {}",
                    p.display()
                )));
            }
            (p, base)
        } else {
            let p = self.resolve_cwd(path.as_deref())?;
            let p_str = p.to_string_lossy();
            let base = self
                .worktrees
                .iter()
                .find(|w| w.path == p_str || Path::new(&w.path) == p.as_path())
                .and_then(|w| w.base_sha.clone());
            (p, base)
        };
        if !dir.is_dir() {
            return Err(CommandError::new(format!(
                "not a directory: {}",
                dir.display()
            )));
        }
        let status = worktree::status_porcelain(&dir)
            .await
            .map_err(|e| CommandError::new(format!("{}: {e}", dir.display())))?;
        let (stat, diff) = worktree::diff(&dir, base_sha.as_deref())
            .await
            .map_err(|e| CommandError::new(format!("{}: {e}", dir.display())))?;
        let total_chars = diff.chars().count();
        let truncated = total_chars > max_chars;
        let diff_out = if truncated {
            let mut s: String = diff.chars().take(max_chars).collect();
            s.push_str("\n… [diff truncated]");
            s
        } else {
            diff
        };
        let untracked: Vec<String> = status
            .lines()
            .filter(|line| line.starts_with("??"))
            .map(|line| line[2..].trim().to_string())
            .collect();
        Ok(json!({
            "path": dir.to_string_lossy(),
            "base_sha": base_sha,
            "status": status,
            "diff_stat": stat,
            "diff": diff_out,
            "truncated": truncated,
            "untracked": untracked,
            "total_diff_chars": total_chars,
        }))
    }
}

pub(crate) const FOLDER_TRUST_REASON: &str = "folder trust confirmation";

fn recent_screen_lower(screen: &str) -> String {
    let recent: Vec<&str> = screen
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(18)
        .collect();
    recent
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase()
}

fn menu_line_is_focused(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('❯')
        || trimmed.starts_with('›')
        || trimmed.starts_with('●')
        || trimmed.starts_with("->")
}

fn strip_menu_focus(line: &str) -> &str {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("->") {
        rest.trim_start()
    } else {
        trimmed
            .strip_prefix('❯')
            .or_else(|| trimmed.strip_prefix('›'))
            .or_else(|| trimmed.strip_prefix('●'))
            .unwrap_or(trimmed)
            .trim_start()
    }
}

/// Parse a TUI menu option line like `❯ 1. Yes, proceed` into
/// `(number, focused, lowercase_text)`.
fn parse_menu_option(line: &str) -> Option<(u32, bool, String)> {
    let focused = menu_line_is_focused(line);
    let rest = strip_menu_focus(line);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let after = &rest[digits.len()..];
    let sep = after.chars().next()?;
    if !matches!(sep, '.' | ')' | ':') {
        return None;
    }
    let text = after[sep.len_utf8()..].trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some((digits.parse().ok()?, focused, text))
}

fn screen_has_confirm_affordance(low: &str) -> bool {
    low.lines()
        .any(|line| menu_line_is_focused(line) || parse_menu_option(line).is_some())
        || low.contains("[y/n]")
        || low.contains("(y/n)")
        || low.contains("[yes/no]")
        || low.contains("(yes/no)")
        || low.contains("y/n?")
}

fn option_is_negative(text: &str) -> bool {
    text.contains("don't trust")
        || text.contains("do not trust")
        || text.contains("deny")
        || text.contains("exit")
        || text.trim_start().starts_with("no")
}

fn option_is_positive(text: &str) -> bool {
    !option_is_negative(text)
        && (text.contains("yes")
            || text.contains("trust")
            || text.contains("proceed")
            || text.contains("continue")
            || text.contains("allow")
            || text.contains("confirm")
            || text.contains("accept"))
}

/// Inspect the bottom of a PTY screen snapshot for interactive first-run /
/// workspace trust prompts (Claude Code, Codex CLI, OpenCode, Gemini CLI,
/// Antigravity) so Konsol can pause or (in Auto mode) confirm the dialog
/// instead of corrupting it with an injected prompt.
pub(crate) fn detect_interactive_gate(screen: &str) -> Option<&'static str> {
    // Only inspect the bottom 18 non-empty lines so historical agent output
    // higher up on the screen does not trigger false positives.
    let low = recent_screen_lower(screen);
    const TRUST_MARKERS: &[&str] = &[
        "do you trust",
        "trust the files",
        "trust the contents",
        "trust the authors",
        "trust this folder",
        "trust this directory",
        "trust this workspace",
        "trust this project",
        "trust this repo",
        "quick safety check",
        "is this a project you created",
        "yes, i trust",
        "allow codex to work",
    ];
    let has_trust_marker = TRUST_MARKERS.iter().any(|m| low.contains(m))
        || (low.contains("trust folder")
            && (low.contains("don't trust")
                || low.contains("do not trust")
                || low.contains("trust parent")));
    // Require an actual prompt affordance (focused/numbered option or y/n
    // prompt) so ordinary agent output mentioning "trust" never triggers
    // keystroke injection into the terminal.
    let direct_codex_prompt = low.contains("allow codex to work");
    if has_trust_marker && (screen_has_confirm_affordance(&low) || direct_codex_prompt) {
        return Some(FOLDER_TRUST_REASON);
    }
    const SETUP_MARKERS: &[&str] = &[
        "select login method",
        "sign in with chatgpt",
        "sign in to continue",
        "please authenticate",
        "choose the text style",
        "select your provider",
    ];
    if SETUP_MARKERS.iter().any(|m| low.contains(m)) {
        return Some("CLI setup / login confirmation");
    }
    None
}

/// True when a PTY screen appears to be showing an interactive prompt/menu or
/// permission request that queued-message injection must not disturb with an
/// Enter keypress.
pub(crate) fn screen_has_blocking_prompt(screen: &str) -> bool {
    if detect_interactive_gate(screen).is_some() {
        return true;
    }
    let low = recent_screen_lower(screen);
    // A *focused* option is required: agents often end a normal answer with a
    // plain numbered list, which must not hold back messages forever.
    let lines: Vec<&str> = low.lines().collect();
    let starts_with_decision = |text: &str| {
        let first_word = text
            .trim_start()
            .split(|c: char| !c.is_alphanumeric())
            .next()
            .unwrap_or("");
        ["yes", "no", "allow", "deny", "approve", "reject"].contains(&first_word)
    };
    // An empty input box below a menu means that menu was already answered.
    let after_input_box = lines
        .iter()
        .rposition(|l| {
            matches!(
                l.trim_matches(|c: char| c.is_whitespace() || c == '│' || c == '|'),
                "❯" | "›" | ">"
            )
        })
        .map_or(0, |i| i + 1);
    let has_menu = (after_input_box..lines.len()).any(|i| {
        let line = lines[i];
        if !menu_line_is_focused(line) {
            return false;
        }
        let option = parse_menu_option(line);
        // `●` is also the bullet of ordinary agent output, so apart from
        // numbered `❯`/`›` options the text must start with a decision word.
        let bullet = line.trim_start().starts_with('●');
        if option.is_some() && !bullet {
            return true;
        }
        if option.is_none() && bullet {
            // `● Yes` is a menu only next to another choice such as `○ No`.
            let is_choice = |j: usize| {
                lines.get(j).is_some_and(|l| {
                    let l = l.trim_start();
                    !l.starts_with('●') && starts_with_decision(l.trim_start_matches('○'))
                })
            };
            if !is_choice(i + 1) && !(i > 0 && is_choice(i - 1)) {
                return false;
            }
        }
        starts_with_decision(&option.map_or_else(|| strip_menu_focus(line).to_string(), |o| o.2))
    });
    let tail: Vec<&str> = low.lines().rev().take(3).collect();
    let has_yn = ["[y/n]", "(y/n)", "[yes/no]", "(yes/no)", "y/n?"]
        .iter()
        .any(|m| tail.iter().any(|line| line.contains(m)));
    // Button rows such as `Allow once   Allow always   Reject`.
    let has_buttons = low.contains("allow once")
        && ["allow always", "always allow", "reject", "deny"]
            .iter()
            .any(|m| low.contains(m));
    const PROMPT_WORDS: &[&str] = &[
        "allow",
        "approve",
        "permission",
        "deny",
        "reject",
        "proceed",
        "confirm",
        "run command",
        "do you want",
        "would you like",
    ];
    has_yn || has_buttons || (has_menu && PROMPT_WORDS.iter().any(|w| low.contains(w)))
}

pub(crate) fn is_folder_trust_screen(screen: &str) -> bool {
    detect_interactive_gate(screen) == Some(FOLDER_TRUST_REASON)
}

/// Choose the keystroke bytes to confirm a directory/folder trust prompt in
/// Auto mode across Claude Code, Codex CLI, Gemini/Antigravity, OpenCode, and
/// generic CLI prompts. Always targets a positive option when the menu focus
/// is currently on a negative choice.
pub(crate) fn folder_trust_confirm_input(screen: &str, attempt: usize) -> Vec<u8> {
    let low = recent_screen_lower(screen);
    let options: Vec<(u32, bool, String)> = low.lines().filter_map(parse_menu_option).collect();
    let has_numbered = !options.is_empty();
    let is_yn = !has_numbered
        && (low.contains("[y/n]")
            || low.contains("(y/n)")
            || low.contains("[yes/no]")
            || low.contains("(yes/no)")
            || low.contains("y/n?"));
    if is_yn {
        return b"y\r".to_vec();
    }
    let negative_focused = options
        .iter()
        .any(|(_, focused, text)| *focused && option_is_negative(text))
        || low.lines().any(|line| {
            menu_line_is_focused(line)
                && parse_menu_option(line).is_none()
                && option_is_negative(&strip_menu_focus(line).to_ascii_lowercase())
        });
    if negative_focused {
        if let Some((num, _, _)) = options.iter().find(|(_, _, text)| option_is_positive(text)) {
            return format!("{num}\r").into_bytes();
        }
        return b"\x1b[A\r".to_vec();
    }
    // Standard TUI trust menus (Claude Code, Codex, Gemini/Antigravity) pre-select
    // a positive option. Send bare Enter first so we never leak a stray digit
    // into the prompt; if a line-buffered CLI ignores bare Enter, fall back to
    // the positive option's number on retry.
    if attempt >= 2 && has_numbered {
        if let Some((num, _, _)) = options.iter().find(|(_, _, text)| option_is_positive(text)) {
            return format!("{num}\r").into_bytes();
        }
        return b"1\r".to_vec();
    }
    b"\r".to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use crate::app::{NewThreadStep, Overlay};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    use konsol_core::{ActionSpec, PermissionDecision};
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    use crate::config::Config;

    struct Harness {
        app: App,
        _term_rx: UnboundedReceiver<konsol_term::TerminalEvent>,
        _acp_rx: UnboundedReceiver<konsol_acp::AcpEvent>,
        _signal_rx: UnboundedReceiver<AppSignal>,
    }

    fn harness_with(cfg: Config, cwd: PathBuf) -> Harness {
        let (term_tx, term_rx) = unbounded_channel();
        let (acp_tx, acp_rx) = unbounded_channel();
        let (signal_tx, signal_rx) = unbounded_channel();
        let mut app = App::new(
            cfg,
            cwd,
            Some("http://127.0.0.1:7777/mcp".to_string()),
            term_tx,
            acp_tx,
            signal_tx,
        );
        app.open_initial(Some(("/bin/sh".to_string(), Vec::new())));
        Harness {
            app,
            _term_rx: term_rx,
            _acp_rx: acp_rx,
            _signal_rx: signal_rx,
        }
    }

    fn harness() -> Harness {
        let cfg = Config {
            inject_agent_context: false,
            ..Default::default()
        };
        harness_with(cfg, std::env::temp_dir())
    }

    async fn wait_contains(app: &App, needle: &str, ms: u64) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(ms) {
            if app
                .terminal_read_value(0, false, 200)
                .map(|v| v["text"].as_str().unwrap_or("").contains(needle))
                .unwrap_or(false)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        false
    }

    fn widget_from(value: Value) -> Widget {
        serde_json::from_value(value).expect("valid widget json")
    }

    #[tokio::test]
    async fn ui_widget_lifecycle_and_actions() {
        let mut h = harness();
        let app = &mut h.app;

        // Default panels: both left and right start empty (left has fixed
        // Shells + Orchestration nav; Activity was removed from right so
        // terminals get full width until MCP widgets or approvals are added).
        let state = app.snapshot();
        assert!(
            state["tabs"][0]["left"]["widgets"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(
            state["tabs"][0]["right"]["widgets"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let widget = widget_from(json!({
            "id": "quality",
            "title": "Quality",
            "kind": "actions",
            "buttons": [
                {"id": "run-tests", "label": "Run tests", "action": {"kind": "terminal_input", "text": "echo ui-action-ok", "submit": true}},
                {"label": "Toast", "action": {"kind": "notify", "message": "hello from test", "level": "success"}}
            ]
        }));
        let added = app
            .execute_command(AppCommand::UiAddWidget {
                tab: None,
                side: Side::Left,
                widget,
            })
            .await
            .unwrap();
        assert_eq!(added["widget_id"], "quality");
        let ids: Vec<&str> = added["action_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], "run-tests");
        let generated = ids[1].to_string();

        // Duplicate action ids are rejected.
        let dup = widget_from(json!({
            "title": "Dup", "kind": "actions",
            "buttons": [{"id": "run-tests", "label": "x", "action": {"kind": "notify", "message": "x"}}]
        }));
        let err = app
            .execute_command(AppCommand::UiAddWidget {
                tab: None,
                side: Side::Left,
                widget: dup,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already used"));

        // Invoke terminal_input -> typed into the shell.
        let invoked = app
            .execute_command(AppCommand::ActionInvoke {
                action_id: "run-tests".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(invoked["kind"], "terminal_input");
        assert!(wait_contains(app, "ui-action-ok", 4000).await);

        // Invoke notify -> toast + activity.
        let invoked = app
            .execute_command(AppCommand::ActionInvoke {
                action_id: generated,
            })
            .await
            .unwrap();
        assert_eq!(invoked["message"], "hello from test");
        assert!(
            app.snapshot()["toasts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["message"] == "hello from test")
        );

        // Update progress widget and reject kind changes.
        let prog =
            widget_from(json!({"id": "p", "title": "Build", "kind": "progress", "value": 10}));
        app.execute_command(AppCommand::UiAddWidget {
            tab: None,
            side: Side::Right,
            widget: prog,
        })
        .await
        .unwrap();
        let updated = app
            .execute_command(AppCommand::UiUpdateWidget {
                tab: None,
                side: Side::Right,
                widget_id: "p".to_string(),
                patch: konsol_core::WidgetPatch {
                    title: None,
                    subtitle: None,
                    body: Some(
                        serde_json::from_value(
                            json!({"kind": "progress", "value": 75, "label": "Build"}),
                        )
                        .unwrap(),
                    ),
                },
            })
            .await
            .unwrap();
        assert_eq!(updated["widget"]["value"].as_f64(), Some(75.0));
        let err = app
            .execute_command(AppCommand::UiUpdateWidget {
                tab: None,
                side: Side::Right,
                widget_id: "p".to_string(),
                patch: konsol_core::WidgetPatch {
                    title: None,
                    subtitle: None,
                    body: Some(
                        serde_json::from_value(json!({"kind": "text", "text": "nope"})).unwrap(),
                    ),
                },
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot change widget kind"));

        // Invalid table rejected, remove works, clear keeps system widgets.
        let bad = widget_from(
            json!({"id": "bad", "kind": "table", "columns": ["a", "b"], "rows": [["one"]]}),
        );
        assert!(
            app.execute_command(AppCommand::UiAddWidget {
                tab: None,
                side: Side::Left,
                widget: bad
            })
            .await
            .is_err()
        );
        let removed = app
            .execute_command(AppCommand::UiRemoveWidget {
                tab: None,
                side: Side::Right,
                widget_id: "p".to_string(),
            })
            .await
            .unwrap();
        assert_eq!(removed["removed"], "p");
        let cleared = app
            .execute_command(AppCommand::UiClearPanel {
                tab: None,
                side: Side::Left,
                keep_system: true,
            })
            .await
            .unwrap();
        assert_eq!(cleared["removed"].as_u64().unwrap(), 1);
        let left = app.snapshot()["tabs"][0]["left"]["widgets"].clone();
        assert!(
            left.as_array().unwrap().is_empty(),
            "only custom widgets are stored; navigation is fixed"
        );
    }

    #[tokio::test]
    async fn tabs_and_terminals_via_commands() {
        let mut h = harness();
        let app = &mut h.app;

        let created = app
            .execute_command(AppCommand::TabCreate {
                spec: TabSpec {
                    title: Some("Second".into()),
                    command: Some("echo second-tab-ok; sleep 20".into()),
                    agent: None,
                    cwd: None,
                },
                activate: true,
            })
            .await
            .unwrap();
        assert_eq!(created["tab_id"], "tab-2");
        assert_eq!(created["active"], true);
        let wait = loop {
            let t = app.terminal_read_value(1, false, 100).unwrap();
            if t["text"].as_str().unwrap().contains("second-tab-ok") {
                break true;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            if !t["alive"].as_bool().unwrap() {
                break t["text"].as_str().unwrap().contains("second-tab-ok");
            }
        };
        assert!(wait, "background command output visible");

        let renamed = app
            .execute_command(AppCommand::TabRename {
                tab: "tab-1".into(),
                title: "main".into(),
            })
            .await
            .unwrap();
        assert_eq!(renamed["title"], "main");
        app.execute_command(AppCommand::TabSelect { tab: "1".into() })
            .await
            .unwrap();
        assert_eq!(app.active, 0);

        app.execute_command(AppCommand::TerminalSend {
            tab: None,
            text: "echo terminal-send-ok".into(),
            submit: true,
        })
        .await
        .unwrap();
        assert!(wait_contains(app, "terminal-send-ok", 4000).await);
        let read = app
            .execute_command(AppCommand::TerminalRead {
                tab: None,
                include_scrollback: false,
                max_lines: 50,
            })
            .await
            .unwrap();
        assert!(read["text"].as_str().unwrap().contains("terminal-send-ok"));

        // Unknown key is rejected, valid keys are accepted.
        assert!(
            app.execute_command(AppCommand::TerminalKey {
                tab: None,
                key: "not-a-key".into()
            })
            .await
            .is_err()
        );
        app.execute_command(AppCommand::TerminalKey {
            tab: None,
            key: "enter".into(),
        })
        .await
        .unwrap();

        // Close the second tab; active selection stays valid.
        let closed = app
            .execute_command(AppCommand::TabClose {
                tab: "tab-2".into(),
            })
            .await
            .unwrap();
        assert_eq!(closed["closed_tab"], "tab-2");
        assert_eq!(app.tabs.len(), 1);
        app.execute_command(AppCommand::TabClose {
            tab: "tab-1".into(),
        })
        .await
        .unwrap();
        assert_eq!(
            app.tabs.len(),
            1,
            "closing the last tab opens a fresh shell"
        );
        assert_ne!(app.tabs[0].id, "tab-1");
    }

    #[tokio::test]
    async fn agent_mailbox_roundtrip() {
        let mut h = harness();
        let app = &mut h.app;
        let sent = app
            .execute_command(AppCommand::MessageSend {
                from: Some("task-7".into()),
                to: "orchestrator".into(),
                message: "API done".into(),
                deliver: false,
            })
            .await
            .unwrap();
        assert_eq!(sent["message"]["read"], false);
        app.execute_command(AppCommand::MessageSend {
            from: Some("orchestrator".into()),
            to: "task-7".into(),
            message: "ship it".into(),
            deliver: false,
        })
        .await
        .unwrap();
        app.execute_command(AppCommand::MessageSend {
            from: Some("orchestrator".into()),
            to: "*".into(),
            message: "standup".into(),
            deliver: false,
        })
        .await
        .unwrap();

        let inbox = app
            .execute_command(AppCommand::MessageInbox {
                task: "orchestrator".into(),
                unread_only: true,
                mark_read: true,
            })
            .await
            .unwrap();
        let texts: Vec<&str> = inbox["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap())
            .collect();
        assert!(texts.contains(&"API done"));
        assert!(texts.contains(&"standup"));
        assert!(!texts.contains(&"ship it"));

        let again = app
            .execute_command(AppCommand::MessageInbox {
                task: "orchestrator".into(),
                unread_only: true,
                mark_read: false,
            })
            .await
            .unwrap();
        assert_eq!(again["count"], 0);

        let worker = app
            .execute_command(AppCommand::MessageInbox {
                task: "task-7".into(),
                unread_only: true,
                mark_read: false,
            })
            .await
            .unwrap();
        let worker_texts: Vec<&str> = worker["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap())
            .collect();
        assert!(worker_texts.contains(&"ship it"));
        assert!(
            app.execute_command(AppCommand::MessageSend {
                from: None,
                to: " ".into(),
                message: "x".into(),
                deliver: false
            })
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn task_create_with_worktree_and_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@e.com"]);
        git(&["config", "user.name", "T"]);
        std::fs::write(repo.join("app.txt"), "v1\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);

        let cfg = Config {
            inject_agent_context: false,
            worktree_root: Some(tmp.path().join("worktrees").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut h = harness_with(cfg, repo.clone());
        let app = &mut h.app;

        let created = app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Patch app".into(),
                    prompt: None,
                    agent: None,
                    command: Some("echo patched > app.txt".into()),
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    worktree: true,
                    base: None,
                    activate: None,
                    parent: None,
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let wt_path = PathBuf::from(created["worktree"]["path"].as_str().unwrap());
        assert_eq!(created["worktree"]["branch"], "konsol/patch-app");
        assert!(wt_path.join("app.txt").exists());

        // Wait for the command task to exit.
        let start = Instant::now();
        let mut status = String::new();
        while start.elapsed() < Duration::from_secs(6) {
            app.on_tick();
            let got = app
                .execute_command(AppCommand::TaskGet {
                    task: task_id.clone(),
                    waiting: false,
                })
                .await
                .unwrap();
            status = got["task"]["status"].as_str().unwrap().to_string();
            if status == "done" || status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(status, "done", "command task should exit successfully");
        let diff = app
            .execute_command(AppCommand::GitDiff {
                path: None,
                task: Some(task_id.clone()),
                max_chars: 10_000,
            })
            .await
            .unwrap();
        assert!(diff["diff"].as_str().unwrap().contains("+patched"));
        assert!(diff["status"].as_str().unwrap().contains("app.txt"));
        assert_eq!(
            std::fs::read_to_string(repo.join("app.txt")).unwrap(),
            "v1\n"
        );

        let wt = wt_path.to_string_lossy().to_string();
        let removed = app
            .execute_command(AppCommand::WorktreeRemove {
                path: wt.clone(),
                force: true,
                delete_branch: true,
            })
            .await
            .unwrap();
        assert_eq!(removed["branch_deleted"], true);
        assert!(!wt_path.exists());
        assert!(
            app.execute_command(AppCommand::WorktreeList { repo: None })
                .await
                .unwrap()["count"]
                == 0
        );
    }

    #[test]
    fn injected_agent_context_mentions_task_and_endpoint() {
        let h = harness();
        let scope = TaskScope {
            writable: vec!["crates/api/**".into()],
            readonly: vec!["crates/core/**".into()],
        };
        let footer = h.app.orchestration_footer(
            "task-3",
            "Build API",
            Path::new("/tmp/x"),
            None,
            Some(TaskRole::Implementer),
            Some(&scope),
            Some("cargo test"),
            &[],
        );
        assert!(footer.contains("task-3"));
        assert!(footer.contains("http://127.0.0.1:7777/mcp?task=task-3"));
        assert!(footer.contains("message_send"));
        assert!(footer.contains("task_complete"));
        assert!(footer.contains("task_set_status"));
        assert!(footer.contains("implementer"));
        assert!(footer.contains("crates/api/**"));
        assert!(footer.contains("cargo test"));
    }

    impl Harness {
        /// Deliver pending terminal, ACP and internal signal events to the app.
        fn pump(&mut self) {
            while let Ok(ev) = self._term_rx.try_recv() {
                self.app.handle_terminal_event(ev);
            }
            while let Ok(ev) = self._acp_rx.try_recv() {
                self.app.handle_acp_event(ev);
            }
            while let Ok(signal) = self._signal_rx.try_recv() {
                self.app.handle_signal(signal);
            }
        }
    }

    fn shell_task_spec(title: &str, parent: Option<&str>) -> TaskSpec {
        TaskSpec {
            title: title.to_string(),
            prompt: None,
            agent: Some("shell".to_string()),
            command: None,
            cwd: None,
            worktree: false,
            base: None,
            activate: Some(false),
            parent: parent.map(str::to_string),
            ..Default::default()
        }
    }

    fn command_task_spec(title: &str, command: &str, parent: Option<&str>) -> TaskSpec {
        TaskSpec {
            title: title.to_string(),
            prompt: None,
            agent: None,
            command: Some(command.to_string()),
            cwd: None,
            worktree: false,
            base: None,
            activate: Some(false),
            parent: parent.map(str::to_string),
            ..Default::default()
        }
    }

    fn fast_cfg() -> Config {
        let mut cfg = Config {
            inject_agent_context: false,
            queue_idle_ms: 200,
            auto_mode: false,
            ..Default::default()
        };
        // A stand-in agent CLI that just echoes what it is told.
        let echo = crate::config::AgentConfig {
            command: "cat".into(),
            runtime: RuntimeKind::Pty,
            ..cfg.agents["shell"].clone()
        };
        cfg.agents.insert("echo-agent".into(), echo);
        cfg
    }

    #[tokio::test]
    async fn delegate_child_result_wakes_parent() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let lead = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    agent: Some("echo-agent".into()),
                    ..shell_task_spec("Lead", None)
                },
                activate: false,
            })
            .await
            .unwrap();
        let lead_task = lead["task_id"].as_str().unwrap().to_string();
        let lead_tab = lead["tab_id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(600)).await;
        h.pump();

        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Child", "echo child-report-123", Some(&lead_task)),
                activate: false,
            })
            .await
            .unwrap();
        let child_task = child["task_id"].as_str().unwrap().to_string();
        assert_eq!(child["task"]["parent_id"], lead_task);

        // Child finishes -> result message posted to parent inbox.
        let start = Instant::now();
        let mut inbox_texts: Vec<String> = Vec::new();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.on_tick();
            let inbox = h
                .app
                .execute_command(AppCommand::MessageInbox {
                    task: lead_task.clone(),
                    unread_only: false,
                    mark_read: false,
                })
                .await
                .unwrap();
            inbox_texts = inbox["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["text"].as_str().unwrap().to_string())
                .collect();
            if inbox_texts
                .iter()
                .any(|t| t.contains("Task result from") && t.contains("child-report-123"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            inbox_texts
                .iter()
                .any(|t| t.contains("Task result from") && t.contains("child-report-123")),
            "result message with screen tail reaches the parent inbox: {inbox_texts:?}"
        );

        // Parent's wake prompt is queued and then delivered into its terminal.
        let start = Instant::now();
        let mut woke = false;
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.on_tick();
            if let Some(ti) = h.app.tabs.iter().position(|t| t.id == lead_tab) {
                let text = h.app.terminal_read_value(ti, false, 200).unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .to_string();
                if text.contains("[konsol] Child task") && text.contains("Child") {
                    woke = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            woke,
            "wake prompt was delivered to the parent agent after it went idle"
        );

        // The finished child stays done.
        let child_state = h
            .app
            .execute_command(AppCommand::TaskGet {
                task: child_task.clone(),
                waiting: false,
            })
            .await
            .unwrap();
        assert_eq!(child_state["task"]["status"], "done");
    }

    #[tokio::test]
    async fn steer_and_queue_modes() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("Busy", None),
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let tab_id = created["tab_id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(600)).await;
        h.pump();

        // Steer makes the shell busy for a second.
        let steered = h
            .app
            .execute_command(AppCommand::TaskSend {
                task: task_id.clone(),
                text: "sleep 1; echo busy-done".into(),
                submit: true,
                mode: SendMode::Steer,
            })
            .await
            .unwrap();
        assert_eq!(steered["queued"], false);
        tokio::time::sleep(Duration::from_millis(120)).await;

        // Auto while busy -> queued, not written yet.
        let queued = h
            .app
            .execute_command(AppCommand::TaskSend {
                task: task_id.clone(),
                text: "echo queued-ok-9".into(),
                submit: true,
                mode: SendMode::Auto,
            })
            .await
            .unwrap();
        assert_eq!(queued["queued"], true);
        assert_eq!(queued["queue_len"], 1);
        let ti = h.app.tabs.iter().position(|t| t.id == tab_id).unwrap();
        let text_now = h.app.terminal_read_value(ti, false, 100).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            !text_now.contains("queued-ok-9"),
            "queued prompt must not be typed while busy"
        );

        // Queue mode always queues.
        let queued2 = h
            .app
            .execute_command(AppCommand::TaskSend {
                task: task_id.clone(),
                text: "echo second-queued".into(),
                submit: true,
                mode: SendMode::Queue,
            })
            .await
            .unwrap();
        assert_eq!(queued2["queue_len"], 2);

        // Once idle, on_tick delivers queued prompts in order.
        let start = Instant::now();
        let mut delivered = false;
        while start.elapsed() < Duration::from_secs(6) {
            h.pump();
            h.app.on_tick();
            let text = h.app.terminal_read_value(ti, false, 200).unwrap()["text"]
                .as_str()
                .unwrap()
                .to_string();
            if text.contains("queued-ok-9") && text.contains("second-queued") {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            delivered,
            "queued prompts delivered after the terminal became idle"
        );
        let task = &h.app.tasks[h.app.resolve_task(&task_id).unwrap()];
        assert!(task.queue.is_empty(), "queue drained");
    }

    #[tokio::test]
    async fn cascade_cancel_stops_running_children_but_keeps_finished_ones() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let lead = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("Lead", None),
                activate: false,
            })
            .await
            .unwrap();
        let lead_id = lead["task_id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(500)).await;
        h.pump();

        let done_child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Finished child", "true", Some(&lead_id)),
                activate: false,
            })
            .await
            .unwrap();
        let done_id = done_child["task_id"].as_str().unwrap().to_string();
        let running_child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("Running child", Some(&lead_id)),
                activate: false,
            })
            .await
            .unwrap();
        let running_id = running_child["task_id"].as_str().unwrap().to_string();

        // Wait for the command child to finish.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.on_tick();
            if h.app.tasks[h.app.resolve_task(&done_id).unwrap()].status == TaskStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&done_id).unwrap()].status,
            TaskStatus::Done
        );

        let cancelled = h
            .app
            .execute_command(AppCommand::TaskCancel {
                task: lead_id.clone(),
                close_tab: true,
                cascade: true,
            })
            .await
            .unwrap();
        let ids: Vec<&str> = cancelled["cancelled_tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(ids.contains(&lead_id.as_str()));
        assert!(ids.contains(&running_id.as_str()));
        assert!(
            !ids.contains(&done_id.as_str()),
            "finished child is not cancelled"
        );
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&done_id).unwrap()].status,
            TaskStatus::Done
        );
        assert!(
            h.app.tasks[h.app.resolve_task(&done_id).unwrap()]
                .tab_id
                .is_some()
        );
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&running_id).unwrap()].status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn shell_exit_auto_closes_tab_and_interactive_new_thread_flow() {
        // Only a shell-like agent preset: the dialog falls back to it, so the
        // test does not depend on real agent CLIs being installed.
        let cfg = Config {
            inject_agent_context: false,
            default_agent: "shell".to_string(),
            agents: std::collections::BTreeMap::from([(
                "shell".to_string(),
                crate::config::AgentConfig::default(),
            )]),
            ..Default::default()
        };
        let mut h = harness_with(cfg, std::env::temp_dir());

        // "+ New shell" pseudo action opens a user shell tab named after its current directory.
        h.app.activate_ui_action("@new-shell");
        h.app.drain_pending().await;
        assert_eq!(h.app.tabs.len(), 2);
        let expected_folder = crate::app::folder_title_for_cwd(&std::env::temp_dir());
        assert_eq!(h.app.tabs[1].title, expected_folder);
        assert_eq!(h.app.active, 1, "new shell tab becomes active");

        // Wait for the shell to finish startup, then send `exit`; retry
        // periodically if the shell was still initializing under heavy CI load.
        let mut last_resend: Option<Instant> = None;
        let start = Instant::now();
        h.app
            .execute_command(AppCommand::TerminalSend {
                tab: None,
                text: "exit".into(),
                submit: true,
            })
            .await
            .unwrap();
        while start.elapsed() < Duration::from_secs(15) && h.app.tabs.len() > 1 {
            h.pump();
            h.app.on_tick();
            if h.app.tabs.len() > 1
                && start.elapsed() > Duration::from_millis(600)
                && last_resend.is_none_or(|t: Instant| t.elapsed() > Duration::from_millis(1500))
            {
                last_resend = Some(Instant::now());
                let _ = h
                    .app
                    .execute_command(AppCommand::TerminalSend {
                        tab: None,
                        text: "exit".into(),
                        submit: true,
                    })
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(h.app.tabs.len(), 1, "exited shell tab auto-closed");

        // Drive the quick new-thread dialog with the keyboard: name -> agent -> prompt.
        h.app.open_new_thread();
        assert!(matches!(h.app.overlay, Some(Overlay::NewThread(_))));
        for ch in "Alpha thread".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        match &h.app.overlay {
            Some(Overlay::NewThread(state)) => assert_eq!(state.step, NewThreadStep::Agent),
            other => panic!("unexpected overlay: {:?}", other.is_some()),
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        match &h.app.overlay {
            Some(Overlay::NewThread(state)) => assert_eq!(state.step, NewThreadStep::Prompt),
            other => panic!("unexpected overlay: {:?}", other.is_some()),
        }
        for ch in "echo from-dialog".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none(), "dialog closes on submit");
        h.app.drain_pending().await;
        assert_eq!(h.app.tasks.len(), 1);
        assert_eq!(h.app.tasks[0].title, "Alpha thread");
        assert_eq!(h.app.tasks[0].agent.as_deref(), Some("shell"));
        assert!(
            !h.app.tasks[0].worktree.is_some(),
            "worktree disabled outside git repos"
        );
        let task_tab = h.app.tasks[0].tab_id.clone().unwrap();
        let start = Instant::now();
        let mut prompt_seen = false;
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            if let Some(ti) = h.app.tabs.iter().position(|t| t.id == task_tab) {
                let text = h.app.terminal_read_value(ti, false, 200).unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .to_string();
                if text.contains("from-dialog") && text.contains("echo from-dialog") {
                    prompt_seen = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            prompt_seen,
            "prompt from the dialog was typed into the new thread's terminal"
        );

        // Ctrl+Esc opens the Quit confirmation dialog; Tab -> Enter cancels, then
        // Ctrl+Esc -> Enter confirms.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::CONTROL,
        )));
        assert!(
            matches!(
                h.app.overlay,
                Some(Overlay::ConfirmQuit { selected: 0, .. })
            ),
            "Ctrl+Esc opens quit confirmation dialog"
        );
        assert!(!h.app.should_quit, "not quitting before confirmation");
        // Switch to Cancel and press Enter -> stays open.
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmQuit { selected: 1, .. })
        ));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(!h.app.should_quit, "Cancel keeps Konsol running");

        // Ctrl+Q also opens the Quit dialog; Enter on OK confirms quit.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmQuit { selected: 0, .. })
        ));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.should_quit, "OK confirms quit");
    }

    #[tokio::test]
    async fn quit_confirm_mouse_click_and_shutdown_kills_child_processes() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut h = harness();
        // Spawn a tab running a shell with a background child process.
        h.app
            .execute_command(AppCommand::TabCreate {
                spec: TabSpec {
                    title: Some("sleeper".into()),
                    command: Some("sleep 60".into()),
                    agent: None,
                    cwd: None,
                },
                activate: false,
            })
            .await
            .unwrap();
        let pid = h.app.tabs[1]
            .terminal
            .handle
            .as_ref()
            .and_then(|t| t.pid())
            .expect("child pid recorded");

        // Open quit dialog and render it so mouse hit rects are populated.
        h.app.request_quit();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        h.app.draw(&mut terminal).unwrap();

        // Click Cancel first -> dialog closes, should_quit remains false.
        let cancel_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@quit:cancel")
            .map(|(r, _)| *r)
            .expect("Cancel button rect");
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: cancel_rect.x + 1,
                row: cancel_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        assert!(h.app.overlay.is_none());
        assert!(!h.app.should_quit);

        // Open again and click OK -> should_quit becomes true.
        h.app.request_quit();
        h.app.draw(&mut terminal).unwrap();
        let ok_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@quit:ok")
            .map(|(r, _)| *r)
            .expect("OK button rect");
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: ok_rect.x + 1,
                row: ok_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        assert!(h.app.should_quit);

        // Shutdown terminates all tabs and kills child process groups.
        h.app.shutdown_all().await;
        assert!(h.app.tabs.is_empty());
        tokio::time::sleep(Duration::from_millis(80)).await;
        #[cfg(unix)]
        {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            assert!(!alive, "child process {pid} must be terminated on shutdown");
        }
    }

    #[tokio::test]
    async fn draw_and_mouse_close_tabs() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut h = harness();
        // Add a second shell tab and a custom widget, then render a frame.
        h.app
            .execute_command(AppCommand::TabCreate {
                spec: TabSpec {
                    title: Some("dev".into()),
                    command: Some("sleep 30".into()),
                    agent: None,
                    cwd: None,
                },
                activate: false,
            })
            .await
            .unwrap();
        let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let rendered: String = (0..32)
            .map(|y| {
                (0..110)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for needle in ["General", "Projects", "+ New shell", "+ New", "≡ List", "×"] {
            assert!(
                rendered.contains(needle),
                "rendered screen contains {needle:?}"
            );
        }
        assert!(
            !rendered.contains("Activity"),
            "Activity right sidebar is removed by default"
        );
        assert!(
            h.app.hits.right_rect.is_none(),
            "right panel is hidden when empty so center terminal gets full width"
        );
        assert!(
            h.app.hits.center_rect.unwrap().width >= 80,
            "center terminal receives expanded horizontal width"
        );
        assert!(
            !rendered.contains("Quick actions"),
            "no default agent buttons on the left"
        );

        // Click the close "×" of the "dev" tab in the left navigation.
        let close_rect = h
            .app
            .hits
            .close_tab_rects
            .iter()
            .find(|(rect, tab_id)| tab_id == "tab-2" && rect.x < 30 && rect.y > 1)
            .map(|(rect, _)| *rect)
            .expect("nav close rect for tab-2");
        let click = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: close_rect.x,
            row: close_rect.y,
            modifiers: KeyModifiers::NONE,
        };
        h.app.handle_event(crossterm::event::Event::Mouse(click));
        assert_eq!(h.app.tabs.len(), 1, "clicking nav × closes the tab");
        assert_eq!(h.app.tabs[0].id, "tab-1");

        // Clicking the "+ New" row under Projects opens the folder picker dialog.
        let draw_again = Terminal::new(TestBackend::new(110, 32));
        let _ = draw_again;
        h.app.draw(&mut terminal).unwrap();
        let new_rect = h.app.hits.action_rects[0]
            .iter()
            .find(|(_, id)| id == "@new-project")
            .map(|(rect, _)| *rect)
            .expect("+ New row is clickable");
        let click = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: new_rect.x + 2,
            row: new_rect.y,
            modifiers: KeyModifiers::NONE,
        };
        h.app.handle_event(crossterm::event::Event::Mouse(click));
        assert!(
            matches!(h.app.overlay, Some(Overlay::FolderPicker { .. })),
            "clicking + New under Projects opens the FolderPicker dialog"
        );
        assert!(
            h.app
                .hits
                .close_tab_rects
                .iter()
                .any(|(_, id)| id == "tab-1"),
            "× for tab-1 is registered in the nav and/or top bar"
        );
    }

    #[test]
    fn action_spec_serialization_roundtrip() {
        let spec: ActionSpec = serde_json::from_value(
            json!({"kind": "agent_task", "title": "T", "prompt": "P", "worktree": true}),
        )
        .unwrap();
        assert!(matches!(spec, ActionSpec::AgentTask { worktree: true, .. }));
    }

    #[tokio::test]
    async fn dag_depends_on_schedules_and_cancels_on_failure() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let t1 = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("Step 1", None),
                activate: false,
            })
            .await
            .unwrap();
        let t1_id = t1["task_id"].as_str().unwrap().to_string();

        let mut t2_spec = command_task_spec("Step 2", "echo step2-ran", Some(&t1_id));
        t2_spec.depends_on = vec![t1_id.clone()];
        let t2 = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: t2_spec,
                activate: false,
            })
            .await
            .unwrap();
        let t2_id = t2["task_id"].as_str().unwrap().to_string();
        assert_eq!(t2["queued"], true);
        assert_eq!(t2["status"], "queued");

        // Completing step 1 schedules and launches step 2 automatically.
        h.app
            .execute_command(AppCommand::TaskSetStatus {
                task: t1_id.clone(),
                status: TaskStatus::Done,
                note: Some("step 1 finished".into()),
            })
            .await
            .unwrap();
        h.app.drain_pending().await;

        let start = Instant::now();
        let mut t2_status = String::new();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.on_tick();
            h.app.drain_pending().await;
            t2_status = h.app.tasks[h.app.resolve_task(&t2_id).unwrap()]
                .status
                .label()
                .to_string();
            if t2_status == "done" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(t2_status, "done", "dependent DAG task ran to completion");

        // If a dependency fails, a queued dependent is automatically cancelled.
        let f1 = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("Fail 1", None),
                activate: false,
            })
            .await
            .unwrap();
        let f1_id = f1["task_id"].as_str().unwrap().to_string();
        let mut f2_spec = command_task_spec("Blocked 2", "true", None);
        f2_spec.depends_on = vec![f1_id.clone()];
        let f2 = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: f2_spec,
                activate: false,
            })
            .await
            .unwrap();
        let f2_id = f2["task_id"].as_str().unwrap().to_string();
        h.app
            .execute_command(AppCommand::TaskSetStatus {
                task: f1_id,
                status: TaskStatus::Failed,
                note: Some("boom".into()),
            })
            .await
            .unwrap();
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&f2_id).unwrap()].status,
            TaskStatus::Cancelled
        );
    }

    #[tokio::test]
    async fn task_complete_with_verify_gate_passes_and_notifies_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ok.flag");
        std::fs::write(&marker, "ready").unwrap();

        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut spec = shell_task_spec("Verified worker", Some("orchestrator"));
        spec.cwd = Some(tmp.path().to_string_lossy().into_owned());
        spec.verify_cmd = Some("test -f ok.flag && echo verify-green".into());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec,
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();

        let comp = h
            .app
            .execute_command(AppCommand::TaskComplete {
                task: task_id.clone(),
                summary: "Implemented endpoint".into(),
                files_changed: vec!["src/api.rs".into()],
                verification: Some("local tests pass".into()),
                risks: vec![],
                followups: vec!["add docs".into()],
            })
            .await
            .unwrap();
        assert_eq!(comp["verifying"], true);

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            if h.app.tasks[h.app.resolve_task(&task_id).unwrap()].status == TaskStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let task = &h.app.tasks[h.app.resolve_task(&task_id).unwrap()];
        assert_eq!(task.status, TaskStatus::Done);
        assert!(task.verification.as_ref().is_some_and(|v| v.passed));

        // Parent inbox receives the structured completion + verification summary.
        let inbox = h
            .app
            .execute_command(AppCommand::MessageInbox {
                task: "orchestrator".into(),
                unread_only: false,
                mark_read: false,
            })
            .await
            .unwrap();
        let msg = inbox["messages"][0]["text"].as_str().unwrap();
        assert!(msg.contains("Implemented endpoint"), "msg: {msg}");
        assert!(msg.contains("verify_gate: PASSED"), "msg: {msg}");
    }

    #[tokio::test]
    async fn acp_task_runs_prompt_and_routes_permissions_and_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock_acp_agent.py");
        std::fs::write(
            &script,
            r#"
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    m = json.loads(line)
    mid = m.get("id")
    meth = m.get("method")
    p = m.get("params") or {}
    if meth == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentInfo":{"name":"mock","version":"1"}}})
    elif meth == "session/new":
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"sess-test-1"}})
    elif meth == "session/prompt":
        sid = p["sessionId"]
        send({"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{
            "sessionId":sid,
            "toolCall":{"toolCallId":"tc-1","title":"Write file","kind":"edit","locations":[{"path":"a.txt"}]},
            "options":[
                {"optionId":"allow_once","name":"Allow","kind":"allow_once"},
                {"optionId":"reject","name":"Reject","kind":"reject_once"}
            ]
        }})
        resp = json.loads(sys.stdin.readline())
        out = resp["result"]["outcome"]["outcome"]
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"outcome=" + out}}}})
        send({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}})
"#,
        )
        .unwrap();

        let mut cfg = fast_cfg();
        cfg.agents.insert(
            "mockacp".into(),
            crate::config::AgentConfig {
                command: "python3".into(),
                args: vec![],
                startup_delay_ms: 0,
                description: "Mock ACP".into(),
                runtime: RuntimeKind::Acp,
                acp_command: Some("python3".into()),
                acp_args: vec!["-u".into(), script.to_string_lossy().into_owned()],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "ACP worker".into(),
                    prompt: Some("edit file".into()),
                    agent: Some("mockacp".into()),
                    permission_policy: Some(PermissionPolicy::AskUser),
                    runtime: Some(RuntimeKind::Acp),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        assert_eq!(created["runtime"], "acp");
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let tab_id = created["tab_id"].as_str().unwrap().to_string();

        // Wait for pending permission request to arrive.
        let start = Instant::now();
        let mut req_id = None;
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            let list = h
                .app
                .execute_command(AppCommand::PermissionList { pending_only: true })
                .await
                .unwrap();
            if list["pending_count"].as_u64().unwrap_or(0) > 0 {
                req_id = list["permissions"][0]["id"].as_str().map(str::to_string);
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let req_id = req_id.expect("ACP permission request should be pending");

        // Approve via MCP command (same path as clicking the right-panel approval button).
        h.app
            .execute_command(AppCommand::PermissionRespond {
                request_id: req_id,
                decision: PermissionDecision::AllowOnce,
            })
            .await
            .unwrap();

        // Wait for turn completion and verify transcript recorded `outcome=selected`.
        let start = Instant::now();
        let mut saw_outcome = false;
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            let read = h
                .app
                .execute_command(AppCommand::TerminalRead {
                    tab: Some(tab_id.clone()),
                    include_scrollback: false,
                    max_lines: 100,
                })
                .await
                .unwrap();
            if read["text"]
                .as_str()
                .unwrap_or("")
                .contains("outcome=selected")
            {
                saw_outcome = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            saw_outcome,
            "ACP agent received approved outcome and streamed reply"
        );
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&task_id).unwrap()]
                .acp_session_id
                .as_deref(),
            Some("sess-test-1")
        );
    }

    #[tokio::test]
    async fn worktree_merge_integrates_task_branch_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "t@e.com"]);
        git(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "init"]);

        let mut cfg = fast_cfg();
        cfg.worktree_root = Some(tmp.path().join("wts").to_string_lossy().into_owned());
        let mut h = harness_with(cfg, repo.clone());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Add feature".into(),
                    command: Some(
                        "echo feat > feat.txt && git add feat.txt && git commit -q -m 'add feat'"
                            .into(),
                    ),
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    worktree: true,
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.on_tick();
            if h.app.tasks[h.app.resolve_task(&task_id).unwrap()].status == TaskStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&task_id).unwrap()].status,
            TaskStatus::Done
        );

        let merged = h
            .app
            .execute_command(AppCommand::WorktreeMerge {
                path: None,
                task: Some(task_id),
                target_branch: None,
                squash: true,
                message: Some("feat: squash merge".into()),
                remove_after: true,
            })
            .await
            .unwrap();
        assert_eq!(merged["merged"], true);
        assert_eq!(merged["removed"], true);
        assert_eq!(
            std::fs::read_to_string(repo.join("feat.txt")).unwrap(),
            "feat\n"
        );
    }

    #[tokio::test]
    async fn hook_event_updates_task_status_and_state_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());

        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("Hooked", None),
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();

        let hook_res = h
            .app
            .execute_command(AppCommand::HookEvent {
                task: Some(task_id.clone()),
                tab: None,
                event: "Stop".into(),
                message: Some("turn ended".into()),
                payload: None,
            })
            .await
            .unwrap();
        assert_eq!(hook_res["ok"], true);
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&task_id).unwrap()].status,
            TaskStatus::Waiting
        );

        let idx = h.app.resolve_task(&task_id).unwrap();
        let send = |event: &str, payload: Value| AppCommand::HookEvent {
            task: Some(task_id.clone()),
            tab: None,
            event: event.into(),
            message: None,
            payload: Some(payload),
        };
        let session = json!({"session_id": "2611e4f8-e2b4"});
        for (event, payload, want) in [
            ("UserPromptSubmit", session, TaskStatus::Working),
            ("PermissionRequest", json!({}), TaskStatus::Waiting),
            ("PostToolUse", json!({}), TaskStatus::Working),
            // Not a question to the user, so the agent is still working.
            (
                "Notification",
                json!({"notification_type": "auth_success"}),
                TaskStatus::Working,
            ),
            (
                "Stop",
                json!({"background_tasks": [{}]}),
                TaskStatus::Working,
            ),
            (
                "session.execution.succeeded",
                json!({}),
                TaskStatus::Waiting,
            ),
        ] {
            h.app.execute_command(send(event, payload)).await.unwrap();
            assert_eq!(h.app.tasks[idx].status, want, "{event}");
        }
        assert_eq!(
            h.app.tasks[idx].acp_session_id.as_deref(),
            Some("2611e4f8-e2b4")
        );
        assert!(
            h.app
                .hook_tabs
                .contains(h.app.tasks[idx].tab_id.as_ref().unwrap())
        );

        // Debounced persist_state flushes on tick (and persist_state_now flushes immediately).
        h.app.persist_state(Some("test_save"), None);
        h.app.on_tick();
        let restored = store.load_snapshot().unwrap().unwrap();
        assert_eq!(restored.tasks.len(), 1);
        assert_eq!(restored.tasks[0].id, task_id);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restarted_terminal_agent_continues_its_session() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("args.log");
        let program = tmp.path().join("claude");
        // Like the real CLI, it refuses a session it does not know.
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$*\" in *gone-session*) exit 1;; esac\nsleep 30\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = fast_cfg();
        cfg.agents.get_mut("claude").unwrap().command = program.to_string_lossy().into_owned();
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let spec = |session: Option<&str>, agent: &str| TaskSpec {
            title: "Resume".into(),
            agent: Some(agent.into()),
            runtime: Some(RuntimeKind::Pty),
            resume_session_id: session.map(str::to_string),
            ..Default::default()
        };
        let lines = |n: usize| {
            let log = log.clone();
            async move {
                for _ in 0..200 {
                    let text = std::fs::read_to_string(&log).unwrap_or_default();
                    if text.lines().count() >= n {
                        return text;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("agent did not start");
            }
        };
        for (n, session) in [None, Some("kept-session"), Some("gone-session")]
            .into_iter()
            .enumerate()
        {
            let created = h
                .app
                .execute_command(AppCommand::TaskCreate {
                    spec: spec(session, "claude"),
                    activate: false,
                })
                .await
                .unwrap();
            let text = lines(n + 1).await;
            let args = text.lines().last().unwrap();
            assert_eq!(args.contains("--resume"), session.is_some(), "{args}");
            let idx = h
                .app
                .resolve_task(created["task_id"].as_str().unwrap())
                .unwrap();
            if session == Some("gone-session") {
                for _ in 0..200 {
                    h.app.on_tick();
                    if h.app.tasks[idx].status == TaskStatus::Failed {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                assert_eq!(h.app.tasks[idx].status, TaskStatus::Failed);
                // The next start must not try the missing session again.
                assert_eq!(h.app.tasks[idx].acp_session_id, None);
            } else {
                assert_eq!(h.app.tasks[idx].acp_session_id.as_deref(), session);
            }
        }
    }

    #[tokio::test]
    async fn orchestration_workspace_ui_roles_models_effort_and_stats() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use konsol_core::{AgentAssignment, EffortLevel};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());

        let mut terminal = Terminal::new(TestBackend::new(130, 38)).unwrap();
        let render_text = |term: &Terminal<TestBackend>| -> String {
            let buf = term.backend().buffer();
            (0..38)
                .map(|y| {
                    (0..130)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // 1. Open "+ New" under Orchestration -> create "Spacecraft" with a goal.
        h.app.activate_ui_action("@new-orchestration");
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::NewOrchestration { step: 0, .. })
        ));
        for ch in "Spacecraft".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        for ch in "Build orbital telemetry".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.orchestrations.len(), 1);
        let orch_id = h.app.orchestrations[0].id.clone();
        assert_eq!(
            h.app.active_orchestration.as_deref(),
            Some(orch_id.as_str())
        );

        // Draw redesigned Orchestration UI screen and check header, links, tabs, toolbar, table.
        h.app.draw(&mut terminal).unwrap();
        let screen = render_text(&terminal);
        for needle in [
            "Spacecraft",
            "Build orbital telemetry",
            "Rename",
            "Goal",
            "Shell",
            "Delete",
            "Overview (0)",
            "Agent Comms (0)",
            "+ Add Agent",
            "Start All",
            "Stop All",
            "AGENT",
            "ROLE",
            "MODEL",
            "EFFORT",
            "WORKTREE",
            "MODE",
        ] {
            assert!(screen.contains(needle), "screen missing {needle:?}");
        }

        // 2. Click [ + Add Agent ] via mouse and add two agents (opencode & claude).
        let add_btn = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == "@orch:add-agent")
            .map(|(r, _)| *r)
            .expect("+ Add Agent hit rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: add_btn.x + 1,
            row: add_btn.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::OrchAddAgent { .. })));
        h.app.draw(&mut terminal).unwrap();
        // Click the first item in the agent list.
        let first_agent_row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@orch-add:0")
            .map(|(r, _)| *r)
            .expect("@orch-add:0 rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: first_agent_row.x + 1,
            row: first_agent_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.overlay.is_none());
        // Add a second agent programmatically as well.
        h.app.add_agent_to_orchestration(&orch_id, "claude");
        assert_eq!(h.app.orchestrations[0].agents.len(), 2);
        let first_aid = h.app.orchestrations[0].agents[0].id.clone();
        let second_aid = h.app.orchestrations[0].agents[1].id.clone();

        // 3. Draw and click ROLE cell on agent 2 -> pick "Planning" preset (index 3).
        h.app.draw(&mut terminal).unwrap();
        let screen = render_text(&terminal);
        assert!(screen.contains("ROLE"));
        assert!(screen.contains("MODEL"));
        assert!(screen.contains("EFFORT"));

        let role_chip_2 = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@oa:role:{second_aid}"))
            .map(|(r, _)| *r)
            .expect("role chip for second agent");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: role_chip_2.x + 1,
            row: role_chip_2.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchRolePicker {
                custom_mode: false,
                ..
            })
        ));
        h.app.draw(&mut terminal).unwrap();
        let role_dialog_text = render_text(&terminal);
        for preset_label in [
            "Lead / Manager",
            "Implementation",
            "Research",
            "Planning",
            "Test",
            "Review",
            "+ Custom...",
        ] {
            assert!(
                role_dialog_text.contains(preset_label),
                "role dialog missing {preset_label:?}"
            );
        }
        let planning_row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@orch-role:3")
            .map(|(r, _)| *r)
            .expect("Planning role hit");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: planning_row.x + 1,
            row: planning_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(
            h.app.orchestrations[0].agents[1].assignment,
            AgentAssignment::Planning
        );

        // 4. Open Task & Role picker for agent 1 -> click "+ Custom..." -> enter title & instructions.
        h.app.open_orch_role_picker(&orch_id, &first_aid);
        h.app.draw(&mut terminal).unwrap();
        let custom_row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@orch-role:6")
            .map(|(r, _)| *r)
            .expect("+ Custom... role hit");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: custom_row.x + 1,
            row: custom_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchRolePicker {
                custom_mode: true,
                custom_field: 0,
                ..
            })
        ));
        for ch in "Telemetry Core".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        for ch in "Design and code the ring buffer for spacecraft packets".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert_eq!(
            h.app.orchestrations[0].agents[0].assignment,
            AgentAssignment::Custom {
                title: "Telemetry Core".to_string(),
                instructions: "Design and code the ring buffer for spacecraft packets".to_string(),
            }
        );

        // 5. Pick Model & Effort for agent 2 via click even on a narrow 100-col screen
        //    and even when `preset.models` is empty (simulating an older config.toml).
        if let Some(claude_cfg) = h.app.cfg.agents.get_mut("claude") {
            claude_cfg.models.clear();
        }
        let mut narrow_term = Terminal::new(TestBackend::new(100, 32)).unwrap();
        h.app.draw(&mut narrow_term).unwrap();
        let model_chip_2 = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@oa:model:{second_aid}"))
            .map(|(r, _)| *r)
            .expect("model chip must remain clickable on narrow terminal");
        let effort_chip_2 = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@oa:effort:{second_aid}"))
            .map(|(r, _)| *r)
            .expect("effort chip must remain clickable on narrow terminal");
        assert!(effort_chip_2.width > 0);
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: model_chip_2.x + 1,
            row: model_chip_2.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchModelPicker { .. })
        ));
        h.app.draw(&mut narrow_term).unwrap();
        let model_row_1 = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@orch-model:1")
            .map(|(r, _)| *r)
            .expect("fallback curated model row when config models is empty");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: model_row_1.x + 1,
            row: model_row_1.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app.orchestrations[0].agents[1].model.is_some(),
            "curated model selected"
        );

        // Now click the Effort chip directly on the narrow terminal!
        h.app.draw(&mut narrow_term).unwrap();
        let effort_chip_2 = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@oa:effort:{second_aid}"))
            .map(|(r, _)| *r)
            .expect("effort chip clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: effort_chip_2.x + 1,
            row: effort_chip_2.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchEffortPicker { .. })
        ));
        h.app.draw(&mut narrow_term).unwrap();
        let high_effort = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@orch-effort:3")
            .map(|(r, _)| *r)
            .expect("high effort row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: high_effort.x + 1,
            row: high_effort.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(h.app.orchestrations[0].agents[1].effort, EffortLevel::High);

        // 5b. Verify clean 2D table navigation:
        //     → moves Role(0) -> Model(1) -> Enter opens Model Picker;
        //     → moves Model(1) -> Effort(2) -> Enter opens Effort Picker;
        //     ↓ switches selected agent while preserving column.
        h.app.orch_selected_agent.insert(orch_id.clone(), 0);
        h.app.orch_selected_field.insert(orch_id.clone(), 0);
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::NONE,
        )));
        assert_eq!(h.app.orch_selected_field.get(&orch_id), Some(&1));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchModelPicker { .. })
        ));
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Right,
            KeyModifiers::NONE,
        )));
        assert_eq!(h.app.orch_selected_field.get(&orch_id), Some(&2));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchEffortPicker { .. })
        ));
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert_eq!(h.app.orch_selected_agent.get(&orch_id), Some(&1));
        assert_eq!(h.app.orch_selected_field.get(&orch_id), Some(&2));

        // 6. Verify persistence roundtrip of orchestrations + custom role + model + effort.
        let restored = store.load_snapshot().unwrap().unwrap();
        assert_eq!(restored.orchestrations.len(), 1);
        assert_eq!(restored.orchestrations[0].name, "Spacecraft");
        assert_eq!(restored.orchestrations[0].agents.len(), 2);
        assert_eq!(
            restored.orchestrations[0].agents[1].effort,
            EffortLevel::High
        );

        // 7. Verify CLI arg generation for model & effort across all 4 supported agents.
        let mut claude_args = Vec::new();
        crate::app::append_model_effort_args(
            &mut claude_args,
            Some("claude"),
            Some("claude-opus-4-6"),
            EffortLevel::High,
        );
        assert_eq!(
            claude_args,
            vec!["--model", "claude-opus-4-6", "--effort", "high"]
        );

        let mut codex_args = Vec::new();
        crate::app::append_model_effort_args(
            &mut codex_args,
            Some("codex"),
            Some("gpt-5.4"),
            EffortLevel::Max,
        );
        assert_eq!(
            codex_args,
            vec!["-m", "gpt-5.4", "-c", "model_reasoning_effort=\"xhigh\""]
        );
        for (model, effort, want) in [
            ("gpt-6.3-astra", EffortLevel::Max, "max"),
            ("gpt-5.6-sol", EffortLevel::Max, "max"),
            ("gpt-5.4", EffortLevel::XHigh, "xhigh"),
        ] {
            let mut args = Vec::new();
            crate::app::append_model_effort_args(&mut args, Some("codex"), Some(model), effort);
            assert_eq!(args[3], format!("model_reasoning_effort=\"{want}\""));
        }

        let mut oc_args = Vec::new();
        crate::app::append_model_effort_args(
            &mut oc_args,
            Some("opencode"),
            Some("anthropic/claude-sonnet-4-6"),
            EffortLevel::High,
        );
        assert!(
            oc_args.is_empty(),
            "interactive opencode must not pass -m flag (rejected by opencode v2+)"
        );
        let oc_cfg_raw = crate::app::build_opencode_config_content(
            Some("http://127.0.0.1:7777/mcp?task=task-1"),
            Some("anthropic/claude-sonnet-4-6"),
            EffortLevel::High,
            Some(json!({"package": "/x"})),
        )
        .expect("opencode config content");
        let oc_cfg: serde_json::Value = serde_json::from_str(&oc_cfg_raw).unwrap();
        assert_eq!(oc_cfg["model"], "anthropic/claude-sonnet-4-6#high");
        assert_eq!(oc_cfg["plugins"][0]["package"], "/x");
        assert_eq!(
            oc_cfg["mcp"]["konsol"]["url"],
            "http://127.0.0.1:7777/mcp?task=task-1"
        );

        let mut agy_args = Vec::new();
        crate::app::append_model_effort_args(
            &mut agy_args,
            Some("antigravity"),
            Some("gemini-4-neon"),
            EffortLevel::Max,
        );
        assert_eq!(
            agy_args,
            vec!["--model", "gemini-4-neon", "--effort", "max"]
        );
    }

    #[tokio::test]
    async fn orchestration_resumes_in_original_workspace_from_any_launch_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let spacecraft_dir = tmp.path().join("konsol-spacecraft");
        let unrelated_dir = tmp.path().join("somewhere-else");
        let state_dir = tmp.path().join("state");
        let orchs_dir = tmp.path().join("konsol-home").join("orchestrations");
        std::fs::create_dir_all(&spacecraft_dir).unwrap();
        std::fs::create_dir_all(&unrelated_dir).unwrap();
        let canonical_spacecraft = std::fs::canonicalize(&spacecraft_dir).unwrap();

        let store = crate::store::StateStore::with_orchestrations_dir(&state_dir, &orchs_dir);

        // Session 1: started inside `konsol-spacecraft`, creates "Spacecraft" orchestration.
        let mut h1 = harness_with(fast_cfg(), spacecraft_dir.clone());
        h1.app.attach_store(store.clone());
        let orch_id = h1
            .app
            .create_orchestration("Spacecraft".into(), Some("Build telemetry core".into()));
        let aid = h1
            .app
            .add_agent_to_orchestration(&orch_id, "shell")
            .unwrap();
        assert!(
            orchs_dir.join(format!("{orch_id}.json")).is_file(),
            "orchestration saved as universal file under orchestrations dir"
        );
        h1.app.shutdown_all().await;

        // Even after clearing transient state.json, ~/.konsol/orchestrations survives.
        store.clear().unwrap();

        // Session 2: started from a completely different directory (`somewhere-else`).
        let mut h2 = harness_with(fast_cfg(), unrelated_dir.clone());
        h2.app.attach_store(store.clone());
        h2.app.restore_persisted_state();
        assert_eq!(h2.app.orchestrations.len(), 1);
        assert_eq!(h2.app.orchestrations[0].name, "Spacecraft");
        assert_eq!(
            PathBuf::from(&h2.app.orchestrations[0].cwd),
            canonical_spacecraft
        );

        // Creating another orchestration in Session 2 must not collide with orch-1.
        let second_id = h2.app.create_orchestration("Other".into(), None);
        assert_ne!(second_id, orch_id);

        // Starting the Spacecraft agent from Session 2 (launched in `somewhere-else`)
        // must launch in `konsol-spacecraft`.
        h2.app.select_orchestration(&orch_id);
        h2.app.start_or_open_orch_agent(&orch_id, &aid, true);
        h2.app.drain_pending().await;
        assert_eq!(h2.app.tasks.len(), 1);
        assert_eq!(
            PathBuf::from(&h2.app.tasks[0].cwd),
            canonical_spacecraft,
            "orchestration agent runs in its original workspace directory"
        );
        let tab_id = h2.app.tasks[0].tab_id.clone().unwrap();
        let tab = h2.app.tabs.iter().find(|t| t.id == tab_id).unwrap();
        assert_eq!(tab.workspace, canonical_spacecraft);

        // Opening a workspace shell via [ Open Shell ] also opens in `konsol-spacecraft`.
        h2.app.select_orchestration(&orch_id);
        h2.app.open_orch_shell(&orch_id);
        h2.app.drain_pending().await;
        let shell_tab = h2.app.tabs.last().unwrap();
        assert_eq!(shell_tab.workspace, canonical_spacecraft);
        h2.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn interactive_trust_gate_pauses_prompt_until_confirmed() {
        // Unit checks for trust & setup screen detection across Claude/Codex/OpenCode/Antigravity.
        assert_eq!(
            detect_interactive_gate(
                "Quick safety check: Is this a project you created or one you trust?\n1. Yes, proceed\n2. No, exit"
            ),
            Some("folder trust confirmation")
        );
        assert_eq!(
            detect_interactive_gate("Allow Codex to work in this directory?"),
            Some("folder trust confirmation")
        );
        assert_eq!(
            detect_interactive_gate("Select login method to authenticate"),
            Some("CLI setup / login confirmation")
        );
        assert_eq!(detect_interactive_gate("Claude Code v2.1\n> "), None);

        // E2E check: spawn a mock agent that shows a Claude-style folder trust prompt,
        // waits for user confirmation, clears screen, then prints any prompt it receives.
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock_trust_cli.py");
        std::fs::write(
            &script,
            r#"
import sys
sys.stdout.write("Quick safety check: Do you trust the files in this folder?\r\n1. Yes, proceed\r\n")
sys.stdout.flush()
choice = sys.stdin.readline().strip()
# Clear screen and show ready prompt once trusted
sys.stdout.write("\x1b[2J\x1b[HREADY> ")
sys.stdout.flush()
prompt = sys.stdin.readline().strip()
sys.stdout.write(f"\r\nGOT_PROMPT:{prompt}\r\n")
sys.stdout.flush()
import time
time.sleep(2)
"#,
        )
        .unwrap();

        let mut cfg = fast_cfg();
        cfg.agents.insert(
            "mocktrust".into(),
            crate::config::AgentConfig {
                command: "python3".into(),
                args: vec!["-u".into(), script.to_string_lossy().into_owned()],
                startup_delay_ms: 250,
                description: "Mock trust CLI".into(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Trusted Claude".into(),
                    prompt: Some("hello-after-trust".into()),
                    agent: Some("mocktrust".into()),
                    runtime: Some(RuntimeKind::Pty),
                    ..Default::default()
                },
                activate: true,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let tab_id = created["tab_id"].as_str().unwrap().to_string();

        // Wait until Konsol detects the trust gate and pauses prompt injection.
        let start = Instant::now();
        let mut paused = false;
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            let t = &h.app.tasks[h.app.resolve_task(&task_id).unwrap()];
            if t.status == TaskStatus::Waiting
                && t.note
                    .as_deref()
                    .is_some_and(|n| n.contains("folder trust confirmation"))
            {
                paused = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(
            paused,
            "Konsol must pause prompt delivery while trust screen is visible"
        );

        // User approves the trust prompt in the tab -> Konsol then delivers the queued prompt!
        h.app
            .execute_command(AppCommand::TerminalSend {
                tab: Some(tab_id.clone()),
                text: "1".into(),
                submit: true,
            })
            .await
            .unwrap();

        let start = Instant::now();
        let mut delivered = false;
        while start.elapsed() < Duration::from_secs(6) {
            h.pump();
            let read = h
                .app
                .execute_command(AppCommand::TerminalRead {
                    tab: Some(tab_id.clone()),
                    include_scrollback: false,
                    max_lines: 50,
                })
                .await
                .unwrap();
            if read["text"]
                .as_str()
                .unwrap_or("")
                .contains("GOT_PROMPT:hello-after-trust")
            {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            delivered,
            "Konsol must deliver the prompt automatically after the user approves the trust screen"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn orchestration_comms_ui_team_routing_and_live_model_filter() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use konsol_core::AgentAssignment;
        use konsol_ui::model::OrchestrationTab;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Spacecraft".into(), Some("Build telemetry".into()));
        let a1 = h
            .app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        let a2 = h
            .app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        h.app
            .apply_orch_role(&orch_id, &a1, AgentAssignment::Implementation);
        h.app
            .apply_orch_role(&orch_id, &a2, AgentAssignment::Research);

        // Start both agents (without leaving the orchestration screen).
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        assert_eq!(h.app.tasks.len(), 2);
        let t1 = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();
        let t2 = h.app.orchestrations[0].agents[1].task_id.clone().unwrap();

        // Both members received the live Team Roster & MCP communication guidance.
        let p1 = h.app.tasks[h.app.resolve_task(&t1).unwrap()]
            .prompt
            .clone()
            .unwrap_or_default();
        assert!(p1.contains("Orchestration Team Roster"));
        assert!(p1.contains("message_send"));

        // Smart teammate routing: t2 addresses t1 by role name "Implementation".
        let sent = h
            .app
            .execute_command(AppCommand::MessageSend {
                from: Some(t2.clone()),
                to: "Implementation".into(),
                message: "Found framing bug in ring.rs".into(),
                deliver: false,
            })
            .await
            .unwrap();
        assert_eq!(sent["message"]["to"], t1);

        // Team channel broadcast to orch_id is visible in teammate t2's inbox.
        h.app
            .execute_command(AppCommand::MessageSend {
                from: Some(t1.clone()),
                to: orch_id.clone(),
                message: "Patched ring.rs, ready for re-check".into(),
                deliver: true,
            })
            .await
            .unwrap();
        let inbox_t2 = h
            .app
            .execute_command(AppCommand::MessageInbox {
                task: t2.clone(),
                unread_only: false,
                mark_read: false,
            })
            .await
            .unwrap();
        assert!(
            inbox_t2["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "Patched ring.rs, ready for re-check"),
            "teammate inbox receives orchestration channel broadcast"
        );

        // Switch Orchestration screen to the dedicated Agent Comms tab ('C') and render it.
        h.app.select_orchestration(&orch_id);
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::SHIFT,
        )));
        assert_eq!(
            h.app.orch_tab.get(&orch_id).copied(),
            Some(OrchestrationTab::Comms)
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let screen: String = (0..34)
            .map(|y| {
                (0..120)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for needle in [
            "All (2)",
            "Direct (1)",
            "Broadcast (1)",
            "Found framing bug in ring.rs",
            "Patched ring.rs, ready for re-check",
            "* All agents (broadcast)",
            "Send",
        ] {
            assert!(screen.contains(needle), "Comms UI missing {needle:?}");
        }
        assert!(
            screen.matches("╭─").count() >= 2 && screen.matches("╰─").count() >= 2,
            "each Agent Comms message should be drawn inside its own bordered box: {screen}"
        );

        // Compose and send a message directly from the Comms UI ('i' -> type -> Enter).
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('i'),
            KeyModifiers::NONE,
        )));
        for ch in "Ship it!".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        h.app.drain_pending().await;
        assert!(
            h.app
                .messages
                .iter()
                .any(|m| m.from == "you" && m.to == orch_id && m.text == "Ship it!"),
            "Comms composer sends message to orchestration team"
        );

        // Live model discovery signal + live filter inside OrchModelPicker.
        let a3 = h
            .app
            .add_agent_to_orchestration(&orch_id, "opencode")
            .unwrap();
        h.app.open_orch_model_picker(&orch_id, &a3);
        h.app
            .handle_signal(crate::app::AppSignal::ModelsDiscovered {
                agent: "opencode".into(),
                models: vec![
                    "openai/gpt-5.4".into(),
                    "anthropic/claude-sonnet-5".into(),
                    "google/gemini-4-neon".into(),
                ],
                source: "opencode models (live)".into(),
            });
        for ch in "sonnet".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(
            h.app.orchestrations[0].agents[2].model.as_deref(),
            Some("anthropic/claude-sonnet-5")
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn delete_orchestration_dialog_confirms_and_preserves_workspace_files() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let workspace_dir = tmp.path().join("my-project");
        let state_dir = tmp.path().join("state");
        let orchs_dir = tmp.path().join("konsol-home").join("orchestrations");
        std::fs::create_dir_all(&workspace_dir).unwrap();
        let important_file = workspace_dir.join("important.txt");
        std::fs::write(&important_file, "do-not-delete").unwrap();

        let store = crate::store::StateStore::with_orchestrations_dir(&state_dir, &orchs_dir);
        let mut h = harness_with(fast_cfg(), workspace_dir.clone());
        h.app.attach_store(store);

        let orch_id = h
            .app
            .create_orchestration("Spacecraft".into(), Some("Keep files safe".into()));
        let aid = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.start_or_open_orch_agent(&orch_id, &aid, false);
        h.app.drain_pending().await;
        let orch_file = orchs_dir.join(format!("{orch_id}.json"));
        assert!(orch_file.is_file());

        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        let render_screen = |term: &Terminal<TestBackend>| -> String {
            (0..34)
                .map(|y| {
                    (0..120)
                        .map(|x| term.backend().buffer()[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Click Delete link on header -> opens typed confirmation dialog.
        h.app.draw(&mut terminal).unwrap();
        let del_btn = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == "@orch:delete")
            .map(|(r, _)| *r)
            .expect("Delete button hit rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: del_btn.x + 1,
            row: del_btn.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteOrchestration { .. })
        ));

        // Render dialog and verify explicit reassurance that project folder/files are NOT deleted
        // and that typing "delete" is required.
        h.app.draw(&mut terminal).unwrap();
        let dialog_text = render_screen(&terminal);
        assert!(dialog_text.contains("Delete Orchestration?"));
        assert!(dialog_text.contains("Your project folder and files on disk will NOT be deleted."));
        assert!(dialog_text.contains("Only removes"));
        assert!(dialog_text.contains("Type delete to confirm:"));

        // Pressing Enter without typing "delete" must NOT delete the orchestration.
        h.app
            .handle_event(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                KeyModifiers::NONE,
            )));
        assert_eq!(h.app.orchestrations.len(), 1);
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteOrchestration { error: Some(_), .. })
        ));

        // Re-render (with error line shown) and click Cancel -> orchestration stays intact.
        h.app.draw(&mut terminal).unwrap();
        let cancel_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@del-orch:cancel")
            .map(|(r, _)| *r)
            .expect("Cancel button rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: cancel_rect.x + 1,
            row: cancel_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.orchestrations.len(), 1);

        // Click the left-sidebar `×` directly on the orchestration row -> opens dialog!
        h.app.draw(&mut terminal).unwrap();
        let sidebar_x = h
            .app
            .hits
            .close_tab_rects
            .iter()
            .find(|(_, tok)| tok == &format!("@orch:{orch_id}"))
            .map(|(r, _)| *r)
            .expect("sidebar × rect for orchestration");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sidebar_x.x,
            row: sidebar_x.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteOrchestration { .. })
        ));

        // Type "delete" and click Delete -> removes orchestration from Konsol & ~/.konsol/orchestrations/
        // while keeping the user's project folder and files completely untouched.
        for ch in "delete".chars() {
            h.app
                .handle_event(Event::Key(crossterm::event::KeyEvent::new(
                    crossterm::event::KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )));
        }
        h.app.draw(&mut terminal).unwrap();
        let confirm_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@del-orch:confirm")
            .map(|(r, _)| *r)
            .expect("Delete confirm button rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: confirm_rect.x + 1,
            row: confirm_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.drain_pending().await;

        assert!(h.app.overlay.is_none());
        assert!(h.app.orchestrations.is_empty());
        assert!(!orch_file.exists(), "universal orchestration JSON removed");
        assert!(workspace_dir.is_dir(), "project folder MUST remain intact");
        assert_eq!(
            std::fs::read_to_string(&important_file).unwrap(),
            "do-not-delete",
            "user files on disk MUST remain untouched"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn right_click_rename_shell_orchestration_title_sync_and_legacy_task_delete() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use konsol_term::TerminalEvent;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();

        // 1. Terminal OSC title sync updates shell tab name automatically when not custom-renamed.
        // 1. Dynamic folder-based shell title sync + agent session title precedence.
        let tab_id = h.app.tabs[0].id.clone();
        let term_id = h.app.tabs[0].terminal.id.clone();
        // Changing directory via OSC 7 updates tab title to the new folder name automatically.
        h.app.handle_terminal_event(TerminalEvent::CwdChanged {
            terminal_id: term_id.clone(),
            cwd: PathBuf::from("/tmp/spacecraft-lab"),
        });
        assert_eq!(h.app.tabs[0].title, "spacecraft-lab");
        assert!(!h.app.tabs[0].agent_title_active);

        // When an agent starts in the shell and emits an OSC 0/2 session title, that wins.
        h.app.handle_terminal_event(TerminalEvent::TitleChanged {
            terminal_id: term_id.clone(),
            title: "Claude Code - spacecraft".into(),
        });
        assert_eq!(h.app.tabs[0].title, "Claude Code - spacecraft");
        assert!(h.app.tabs[0].agent_title_active);
        assert!(!h.app.tabs[0].custom_title);

        // Background poll for the same CWD must NOT clobber the active agent session title.
        h.app.handle_signal(crate::app::AppSignal::ShellCwdUpdated {
            tab_id: tab_id.clone(),
            cwd: PathBuf::from("/tmp/spacecraft-lab"),
        });
        assert_eq!(h.app.tabs[0].title, "Claude Code - spacecraft");

        // When the agent exits and the shell emits a generic title ("zsh"), tab reverts to folder name.
        h.app.handle_terminal_event(TerminalEvent::TitleChanged {
            terminal_id: term_id.clone(),
            title: "zsh".into(),
        });
        assert_eq!(h.app.tabs[0].title, "spacecraft-lab");
        assert!(!h.app.tabs[0].agent_title_active);

        // Re-apply agent title before right-click rename test below.
        h.app.handle_terminal_event(TerminalEvent::TitleChanged {
            terminal_id: term_id.clone(),
            title: "Claude Code - spacecraft".into(),
        });
        assert_eq!(h.app.tabs[0].title, "Claude Code - spacecraft");
        assert!(!h.app.tabs[0].custom_title);

        // 2. Right-click shell row in left sidebar -> rename it -> locks custom_title = true.
        h.app.draw(&mut terminal).unwrap();
        let shell_row = h.app.hits.action_rects[0]
            .iter()
            .find(|(_, id)| id == &format!("@tab:{tab_id}"))
            .map(|(r, _)| *r)
            .expect("shell row rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: shell_row.x + 2,
            row: shell_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::Rename { .. })));
        // Clear existing text and type "Backend Shell"
        for _ in 0..32 {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::NONE,
            )));
        }
        for ch in "Backend Shell".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(h.app.tabs[0].title, "Backend Shell");
        assert!(h.app.tabs[0].custom_title);

        // Subsequent terminal title or CWD changes must NOT overwrite user's custom rename.
        h.app.handle_terminal_event(TerminalEvent::TitleChanged {
            terminal_id: term_id.clone(),
            title: "zsh".into(),
        });
        h.app.handle_terminal_event(TerminalEvent::CwdChanged {
            terminal_id: term_id,
            cwd: PathBuf::from("/tmp/other-folder"),
        });
        assert_eq!(h.app.tabs[0].title, "Backend Shell");

        // 3. Create an orchestration and right-click it in left sidebar -> rename it.
        let orch_id = h.app.create_orchestration("OldName".into(), None);
        h.app.draw(&mut terminal).unwrap();
        let orch_row = h.app.hits.action_rects[0]
            .iter()
            .find(|(_, id)| id == &format!("@orch:{orch_id}"))
            .map(|(r, _)| *r)
            .expect("orch row rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            column: orch_row.x + 2,
            row: orch_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::Rename { .. })));
        for _ in 0..16 {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::NONE,
            )));
        }
        for ch in "NewOrch".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(h.app.orchestrations[0].name, "NewOrch");

        // 4. Broken/legacy standalone task with no open tab shows `×` in sidebar and deletes
        //    only after typing "delete".
        h.app.tasks.push(konsol_core::Task {
            id: "task-legacy".into(),
            title: "Broken Legacy Task".into(),
            agent: Some("claude".into()),
            command: None,
            prompt: None,
            cwd: tmp.path().to_string_lossy().into_owned(),
            status: konsol_core::TaskStatus::Cancelled,
            tab_id: None,
            terminal_id: None,
            worktree: None,
            parent_id: None,
            parent_notified: true,
            parent_needs_input_notified: false,
            wake_notices: Vec::new(),
            queue: Vec::new(),
            created_at: "10:00:00".into(),
            updated_at: "10:00:00".into(),
            exit_code: None,
            note: Some("previous session ended".into()),
            runtime: konsol_core::RuntimeKind::Pty,
            role: None,
            scope: None,
            depends_on: Vec::new(),
            verify_cmd: None,
            max_verify_retries: 0,
            verification: None,
            verifying: false,
            verify_epoch: 0,
            completion: None,
            permission_policy: konsol_core::PermissionPolicy::AutoInWorktree,
            acp_session_id: None,
            model: None,
            effort: konsol_core::EffortLevel::Default,
            orchestration_id: None,
            pending_spec: None,
            repo: None,
        });
        h.app.draw(&mut terminal).unwrap();
        let legacy_x = h
            .app
            .hits
            .close_tab_rects
            .iter()
            .find(|(_, tok)| tok == "@task:task-legacy")
            .map(|(r, _)| *r)
            .expect("legacy broken task has clickable × in left sidebar");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: legacy_x.x,
            row: legacy_x.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteOrchestration { .. })
        ));
        for ch in "delete".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.tasks.is_empty(), "legacy broken task removed cleanly");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn verify_gate_cannot_be_bypassed_and_cancelled_task_stays_locked() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let mut spec = shell_task_spec("Guarded", None);
        spec.verify_cmd = Some("echo verify-fail && exit 1".into());
        spec.max_verify_retries = Some(0);

        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec,
                activate: false,
            })
            .await
            .unwrap();
        let tid = created["task_id"].as_str().unwrap().to_string();

        // Attempting to mark Done via TaskSetStatus MUST route through verify_cmd, not bypass it.
        let res = h
            .app
            .execute_command(AppCommand::TaskSetStatus {
                task: tid.clone(),
                status: TaskStatus::Done,
                note: Some("trying to bypass".into()),
            })
            .await
            .unwrap();
        assert_eq!(res["verifying"], true);

        // Wait for the verification command (`exit 1`) to complete and mark the task Failed.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            let st = h.app.tasks[h.app.resolve_task(&tid).unwrap()].status;
            if st == TaskStatus::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let idx = h.app.resolve_task(&tid).unwrap();
        assert_eq!(h.app.tasks[idx].status, TaskStatus::Failed);
        assert!(!h.app.tasks[idx].verifying);

        // Now create a second task, cancel it, and verify it stays locked against Done & delayed verification.
        let created2 = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("CancelMe", None),
                activate: false,
            })
            .await
            .unwrap();
        let tid2 = created2["task_id"].as_str().unwrap().to_string();
        h.app
            .execute_command(AppCommand::TaskCancel {
                task: tid2.clone(),
                close_tab: false,
                cascade: false,
            })
            .await
            .unwrap();
        assert!(
            h.app
                .execute_command(AppCommand::TaskSetStatus {
                    task: tid2.clone(),
                    status: TaskStatus::Done,
                    note: None,
                })
                .await
                .is_err(),
            "cancelled task must reject TaskSetStatus(Done)"
        );
        assert!(
            h.app
                .execute_command(AppCommand::TaskComplete {
                    task: tid2.clone(),
                    summary: "too late".into(),
                    files_changed: Vec::new(),
                    verification: None,
                    risks: Vec::new(),
                    followups: Vec::new(),
                })
                .await
                .is_err(),
            "cancelled task must reject TaskComplete"
        );
        // Simulate a delayed VerificationFinished arriving after cancellation.
        h.app
            .handle_signal(crate::app::AppSignal::VerificationFinished {
                task_id: tid2.clone(),
                command: "true".into(),
                passed: true,
                exit_code: Some(0),
                output: "ok".into(),
                attempts: 1,
                epoch: 0,
                completion_gate: true,
            });
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&tid2).unwrap()].status,
            TaskStatus::Cancelled,
            "delayed verification must not resurrect a cancelled task"
        );

        // Verify output cap trims >8KB payloads.
        let huge = "x".repeat(20_000);
        let capped = crate::app::cap_verify_output(&huge, 8192);
        assert!(capped.len() < 9000 && capped.contains("truncated"));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn per_task_token_enforces_caller_identity_and_ownership() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let a = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("TaskA", None),
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let b = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("TaskB", None),
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let child_of_a = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: shell_task_spec("ChildOfA", Some(&a)),
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let tok_a = h
            .app
            .task_tokens
            .get(&a)
            .cloned()
            .expect("token issued for TaskA");

        // Wrong token is rejected.
        let bad_caller = konsol_core::CallerIdentity {
            task_id: Some(a.clone()),
            tab_id: None,
            token: Some("wrong-token".into()),
            operator: false,
        };
        assert!(
            h.app
                .execute_command_as(
                    bad_caller,
                    AppCommand::TaskSetStatus {
                        task: a.clone(),
                        status: TaskStatus::Waiting,
                        note: None,
                    },
                )
                .await
                .is_err()
        );

        let caller_a = konsol_core::CallerIdentity {
            task_id: Some(a.clone()),
            tab_id: None,
            token: Some(tok_a),
            operator: false,
        };
        // TaskA CAN update itself.
        h.app
            .execute_command_as(
                caller_a.clone(),
                AppCommand::TaskSetStatus {
                    task: a.clone(),
                    status: TaskStatus::Waiting,
                    note: Some("self ok".into()),
                },
            )
            .await
            .unwrap();

        // TaskA CANNOT cancel unrelated TaskB.
        assert!(
            h.app
                .execute_command_as(
                    caller_a.clone(),
                    AppCommand::TaskCancel {
                        task: b.clone(),
                        close_tab: false,
                        cascade: false,
                    },
                )
                .await
                .is_err()
        );

        // TaskA CAN manage its own descendant ChildOfA.
        h.app
            .execute_command_as(
                caller_a.clone(),
                AppCommand::TaskCancel {
                    task: child_of_a.clone(),
                    close_tab: false,
                    cascade: false,
                },
            )
            .await
            .unwrap();

        // TaskA cannot spoof `from = TaskB` when sending a message.
        h.app
            .execute_command_as(
                caller_a,
                AppCommand::MessageSend {
                    from: Some(b.clone()),
                    to: b.clone(),
                    message: "hi from real sender".into(),
                    deliver: false,
                },
            )
            .await
            .unwrap();
        let last_msg = h.app.messages.last().unwrap();
        assert_eq!(
            last_msg.from, a,
            "spoofed `from` must be overwritten with verified caller"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn worktree_rolls_back_on_early_launch_error() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().to_path_buf();
        let git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(st.status.success(), "git {:?} failed", args);
        };
        git(&["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        let mut cfg = fast_cfg();
        cfg.worktree_root = Some(tmp.path().join("wts").to_string_lossy().into_owned());
        let mut h = harness_with(cfg, repo.clone());
        // Requesting an unknown agent preset fails inside `prep_result` AFTER worktree
        // creation -> must roll back both worktree & temporary konsol/* branch.
        let mut bad_spec = shell_task_spec("WillFail", None);
        bad_spec.agent = Some("nonexistent-agent-xyz".into());
        bad_spec.worktree = true;
        bad_spec.cwd = Some(repo.to_string_lossy().into_owned());

        let err = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: bad_spec,
                activate: false,
            })
            .await
            .unwrap_err();
        assert!(
            err.0.to_lowercase().contains("acp") || err.0.to_lowercase().contains("unknown"),
            "unexpected error: {}",
            err.0
        );
        assert!(
            h.app.worktrees.is_empty(),
            "worktree record must be rolled back"
        );

        let wt_list = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["worktree", "list", "--porcelain"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .to_string();
        assert_eq!(
            wt_list.matches("worktree ").count(),
            1,
            "only main worktree should remain after rollback: {wt_list}"
        );
        let branches = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["branch", "--list", "konsol/*"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .to_string();
        assert!(
            branches.trim().is_empty(),
            "temporary konsol/* branch must be deleted on rollback: {branches}"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn confirm_remove_running_agent_broadcast_read_by_queued_messages_and_transitive_dag() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h.app.create_orchestration("TeamFlow".into(), None);
        let a1 = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let a2 = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();

        // 1. Sending Comms message to unstarted member queues it and shows it immediately.
        h.app.orch_comms_target.insert(orch_id.clone(), 2); // agent 2 (unstarted)
        h.app
            .orch_comms_input
            .insert(orch_id.clone(), "queued hello".into());
        h.app.send_orch_comms_message(&orch_id);
        assert_eq!(
            h.app
                .pending_member_messages
                .get(&a2)
                .map(|v| v.len())
                .unwrap_or(0),
            1,
            "message for unstarted member should be queued"
        );

        // Start both agents -> queued message for a2 is flushed into its task queue / terminal.
        h.app.start_or_open_orch_agent(&orch_id, &a1, false);
        h.app.start_or_open_orch_agent(&orch_id, &a2, false);
        h.app.drain_pending().await;
        assert!(
            !h.app.pending_member_messages.contains_key(&a2),
            "queued messages must be flushed when member starts"
        );

        // 2. Backspace in orchestration overview must NOT remove agents, and `d` on a running
        //    agent must open ConfirmRemoveAgent (defaulting to Cancel).
        h.app.select_orchestration(&orch_id);
        h.app.orch_selected_agent.insert(orch_id.clone(), 0);
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Backspace,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.orchestrations[0].agents.len(), 2);

        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('d'),
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmRemoveAgent { selected: 1, .. })
        ));
        // Esc cancels safely.
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.orchestrations[0].agents.len(), 2);

        // 3. Per-recipient `read_by` on broadcast messages.
        let t1 = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();
        let t2 = h.app.orchestrations[0].agents[1].task_id.clone().unwrap();
        h.app
            .execute_command(AppCommand::MessageSend {
                from: Some("you".into()),
                to: orch_id.clone(),
                message: "broadcast announcement".into(),
                deliver: false,
            })
            .await
            .unwrap();
        let inbox1 = h
            .app
            .execute_command(AppCommand::MessageInbox {
                task: t1.clone(),
                unread_only: true,
                mark_read: true,
            })
            .await
            .unwrap();
        assert!(
            inbox1["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "broadcast announcement")
        );
        // Second reader must STILL see the broadcast as unread!
        let inbox2 = h
            .app
            .execute_command(AppCommand::MessageInbox {
                task: t2.clone(),
                unread_only: true,
                mark_read: true,
            })
            .await
            .unwrap();
        assert!(
            inbox2["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "broadcast announcement"),
            "second teammate must still see unread broadcast after first read it"
        );
        // First reader checking unread again no longer sees it.
        let inbox1_again = h
            .app
            .execute_command(AppCommand::MessageInbox {
                task: t1,
                unread_only: true,
                mark_read: false,
            })
            .await
            .unwrap();
        assert!(
            !inbox1_again["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "broadcast announcement")
        );

        // 4. Transitive DAG failure cancellation: A -> B -> C.
        let mut sa = command_task_spec("DagA", "exit 1", None);
        sa.worktree = false;
        let ta = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: sa,
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut sb = command_task_spec("DagB", "echo b", None);
        sb.depends_on = vec![ta.clone()];
        let tb = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: sb,
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut sc = command_task_spec("DagC", "echo c", None);
        sc.depends_on = vec![tb.clone()];
        let tc = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: sc,
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.on_tick();
            h.app.drain_pending().await;
            let st_c = h.app.tasks[h.app.resolve_task(&tc).unwrap()].status;
            if st_c == TaskStatus::Cancelled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&ta).unwrap()].status,
            TaskStatus::Failed
        );
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&tb).unwrap()].status,
            TaskStatus::Cancelled
        );
        assert_eq!(
            h.app.tasks[h.app.resolve_task(&tc).unwrap()].status,
            TaskStatus::Cancelled,
            "transitive dependent C must be cancelled when A fails"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn plugins_dialog_and_drag_select_copy_on_shell_and_orchestration() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();

        // 1. ACP adapters overlay (top-bar Plugins button was removed; it is
        // reached from Settings or directly).
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app.hits.plugins.is_none(),
            "Plugins button must not be rendered in the top bar"
        );
        h.app.open_plugins();
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::Plugins { selected: 0 })
        ));
        assert_eq!(h.app.plugins.len(), 4);
        // Mouse wheel scrolls inside dialogs (Plugins & Model Picker).
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 40,
            row: 12,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::Plugins { selected: 1 })
        ));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 40,
            row: 12,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::Plugins { selected: 0 })
        ));
        h.app.draw(&mut terminal).unwrap();
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(h.app.overlay.is_none());

        // 2. Drag-to-select on Orchestration screen extracts rendered text and copies.
        let orch_id = h
            .app
            .create_orchestration("CopyableOrch".into(), Some("Ship clean copy".into()));
        h.app.select_orchestration(&orch_id);
        h.app.draw(&mut terminal).unwrap();
        let center = h.app.hits.center_inner.expect("center_inner hit rect");
        assert!(
            h.app
                .hits
                .center_lines
                .iter()
                .any(|l| l.contains("CopyableOrch")),
            "orchestration center_lines should capture rendered screen text"
        );
        let row_with_title = h
            .app
            .hits
            .center_lines
            .iter()
            .position(|l| l.contains("CopyableOrch"))
            .unwrap() as u16;
        let y = center.y + row_with_title;
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: center.x,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: center.x + 25,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        let sel = h.app.selection.expect("drag creates active selection");
        let extracted = h.app.extract_selection_text(sel);
        assert!(
            extracted.contains("CopyableOrch"),
            "extracted selection should contain selected orchestration text: {extracted:?}"
        );
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: center.x + 25,
            row: y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app.toasts.iter().any(|t| t.message.contains("Copied")),
            "mouse release auto-copies selection to clipboard"
        );

        // 3. Drag-to-select on Shell screen works identically.
        h.app.active_orchestration = None;
        h.app
            .execute_command(AppCommand::TerminalSend {
                tab: None,
                text: "echo COPY_SHELL_MARKER_99".into(),
                submit: true,
            })
            .await
            .unwrap();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            h.app.draw(&mut terminal).unwrap();
            if h.app
                .hits
                .center_lines
                .iter()
                .any(|l| l.contains("COPY_SHELL_MARKER_99"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let sh_center = h.app.hits.center_inner.unwrap();
        let sh_row = h
            .app
            .hits
            .center_lines
            .iter()
            .position(|l| l.contains("COPY_SHELL_MARKER_99"))
            .expect("shell output captured in center_lines") as u16;
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sh_center.x,
            row: sh_center.y + sh_row,
            modifiers: KeyModifiers::SHIFT,
        }));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: sh_center.x + 35,
            row: sh_center.y + sh_row,
            modifiers: KeyModifiers::SHIFT,
        }));
        let sh_sel = h.app.selection.expect("shift-drag selects inside shell");
        let sh_extracted = h.app.extract_selection_text(sh_sel);
        assert!(
            sh_extracted.contains("COPY_SHELL_MARKER_99"),
            "shell selection extracted: {sh_extracted:?}"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn agent_color_picker_dialog_and_comms_coloring() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use konsol_core::AgentColor;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::Color;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();

        // Brand-aligned default colors per agent.
        assert_eq!(AgentColor::default_for_agent("claude"), AgentColor::Orange);
        assert_eq!(AgentColor::default_for_agent("agy"), AgentColor::Purple);
        assert_eq!(
            AgentColor::default_for_agent("antigravity"),
            AgentColor::Purple
        );
        assert_eq!(AgentColor::default_for_agent("codex"), AgentColor::Cyan);
        assert_eq!(AgentColor::default_for_agent("opencode"), AgentColor::Green);

        let orch_id = h.app.create_orchestration("ColorOrch".into(), None);
        let aid = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.select_orchestration(&orch_id);
        h.app.draw(&mut terminal).unwrap();

        // Click the COLOR cell on the agent row -> opens Choose Agent Color dialog.
        let color_rect = h
            .app
            .hits
            .center_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@oa:color:{aid}"))
            .map(|(r, _)| *r)
            .expect("agent row should have clickable @oa:color hit rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: color_rect.x + 1,
            row: color_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchColorPicker { selected: 0, .. })
        ));
        h.app.draw(&mut terminal).unwrap();

        // Click Orange in the dialog (`AgentColor::ALL` index for Orange).
        let orange_idx = AgentColor::ALL
            .iter()
            .position(|c| *c == AgentColor::Orange)
            .unwrap();
        let orange_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@orch-color:{orange_idx}"))
            .map(|(r, _)| *r)
            .expect("color dialog row for Orange should be clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: orange_rect.x + 1,
            row: orange_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.orchestrations[0].agents[0].color, AgentColor::Orange);

        // Post a message from this agent and render Agent Comms tab -> text uses Orange RGB!
        h.app.messages.push(konsol_core::AgentMessage {
            id: "msg-c1".into(),
            at: "12:00:00".into(),
            from: aid.clone(),
            to: orch_id.clone(),
            text: "ORANGE_BODY_TEXT".into(),
            read: false,
            read_by: Vec::new(),
        });
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('2'),
            KeyModifiers::NONE,
        )));
        h.app.draw(&mut terminal).unwrap();

        let (r, g, b) = AgentColor::Orange.rgb().unwrap();
        let expected_rgb = Color::Rgb(r, g, b);
        let buf = terminal.backend().buffer();
        let mut found_colored_body = false;
        for y in 0..buf.area.height {
            let row_str: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            if let Some(col_byte) = row_str.find("ORANGE_BODY_TEXT") {
                let col_idx = row_str[..col_byte].chars().count() as u16;
                if buf[(col_idx, y)].fg == expected_rgb {
                    found_colored_body = true;
                }
            }
        }
        assert!(
            found_colored_body,
            "Agent Comms message body text should render in the agent's selected Orange RGB color"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn settings_dialog_accent_presets_custom_hex_and_plugins_jump() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::Color;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();

        // 1. Cmd+Shift+P opens Settings dialog.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('P'),
            KeyModifiers::SUPER | KeyModifiers::SHIFT,
        )));
        assert!(matches!(h.app.overlay, Some(Overlay::Settings { .. })));
        h.app.draw(&mut terminal).unwrap();

        // Click Orange preset (index 3 in ThemeAccentPreset::ALL).
        let orange_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:accent:3")
            .map(|(r, _)| *r)
            .expect("Settings should have clickable Orange accent row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: orange_rect.x + 2,
            row: orange_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(h.app.cfg.ui.accent, "orange");
        assert_eq!(h.app.theme.accent, Color::Rgb(246, 157, 80));

        // Enter custom #FF5500 hex color.
        let hex_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:hex")
            .map(|(r, _)| *r)
            .expect("Settings should have clickable Custom Hex row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hex_rect.x + 2,
            row: hex_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        for ch in "FF5500".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(h.app.cfg.ui.accent, "#FF5500");
        assert_eq!(h.app.theme.accent, Color::Rgb(0xFF, 0x55, 0x00));
        assert_eq!(h.app.theme.border_focus, Color::Rgb(0xFF, 0x55, 0x00));

        // Edit MCP server port in Settings -> queues live server restart with new port.
        choose_setting(&mut h, konsol_ui::settings::Row::Port as usize);
        h.app.draw(&mut terminal).unwrap();
        let port_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:mcp-port")
            .map(|(r, _)| *r)
            .expect("Settings should have clickable MCP Port row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: port_rect.x + 2,
            row: port_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        for _ in 0..5 {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::NONE,
            )));
        }
        for ch in "8901".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(h.app.cfg.mcp.port, 8901);
        assert!(h.app.cfg.mcp.enabled);
        assert_eq!(
            h.app.pending_mcp_restart.take(),
            Some((true, "127.0.0.1".to_string(), 8901))
        );
        h.app.on_mcp_server_restarted(
            true,
            8901,
            Some("http://127.0.0.1:8901/mcp".to_string()),
            Some(8901),
            None,
        );
        assert_eq!(h.app.mcp_url.as_deref(), Some("http://127.0.0.1:8901/mcp"));

        // Toggle MCP server off in Settings -> queues stop request.
        choose_setting(&mut h, konsol_ui::settings::Row::Server as usize);
        h.app.draw(&mut terminal).unwrap();
        let toggle_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:mcp-toggle")
            .map(|(r, _)| *r)
            .expect("Settings should have clickable MCP Status toggle row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: toggle_rect.x + 2,
            row: toggle_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.cfg.mcp.enabled);
        assert_eq!(
            h.app.pending_mcp_restart.take(),
            Some((false, "127.0.0.1".to_string(), 8901))
        );

        // Clicking ACP Plugins inside Settings opens Overlay::Plugins.
        choose_setting(&mut h, konsol_ui::settings::Row::Plugins as usize);
        h.app.draw(&mut terminal).unwrap();
        let plug_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:plugins")
            .map(|(r, _)| *r)
            .expect("Settings should have ACP Plugins jump button");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: plug_rect.x + 2,
            row: plug_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::Plugins { .. })));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn customizable_action_ribbon_mcp_tools_multiline_tui_and_click() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();

        // Initially empty.
        let initial = h
            .app
            .execute_command(AppCommand::ToolbarGet {
                scope: None,
                cwd: None,
            })
            .await
            .unwrap();
        assert_eq!(initial["layout_mode"], "empty");

        // Add a single-line global button -> layout_mode becomes single_line.
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Global,
                cwd: None,
                button: ToolbarButton {
                    id: "ping".into(),
                    label: "Ping".into(),
                    icon: vec!["▶".into()],
                    description: Some("notify ping".into()),
                    tone: Tone::Info,
                    icon_only: false,
                    action: ActionSpec::Notify {
                        message: "toolbar-ping-ok".into(),
                        level: Some(Tone::Success),
                    },
                },
            })
            .await
            .unwrap();
        let single = h
            .app
            .execute_command(AppCommand::ToolbarGet {
                scope: None,
                cwd: None,
            })
            .await
            .unwrap();
        assert_eq!(single["layout_mode"], "single_line");

        // Add a 2-line TUI art project button -> layout_mode dynamically switches to multi_line_tui!
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Project,
                cwd: Some(tmp.path().to_string_lossy().into_owned()),
                button: ToolbarButton {
                    id: "run-app".into(),
                    label: "Run App".into(),
                    icon: vec!["╭─▶─╮".into(), "╰───╯".into()],
                    description: Some("run dev server".into()),
                    tone: Tone::Success,
                    icon_only: false,
                    action: ActionSpec::Notify {
                        message: "ran-custom-tui-action".into(),
                        level: Some(Tone::Success),
                    },
                },
            })
            .await
            .unwrap();
        let multi = h
            .app
            .execute_command(AppCommand::ToolbarGet {
                scope: None,
                cwd: None,
            })
            .await
            .unwrap();
        assert_eq!(multi["layout_mode"], "multi_line_tui");

        // Render and verify 3-line tile hit rect exists, then click it!
        h.app.draw(&mut terminal).unwrap();
        let tile_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:project:run-app")
            .map(|(r, _)| *r)
            .expect("multi-line TUI toolbar button should be clickable");
        assert_eq!(
            tile_rect.height, 3,
            "multi-line TUI button renders 3 rows tall"
        );
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: tile_rect.x + 1,
            row: tile_rect.y + 1,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app
                .toasts
                .iter()
                .any(|t| t.message.contains("ran-custom-tui-action")),
            "clicking Action Ribbon button executes its action"
        );

        // Remove the project button -> drops back to single_line.
        h.app
            .execute_command(AppCommand::ToolbarRemoveButton {
                scope: ToolbarScope::Project,
                cwd: Some(tmp.path().to_string_lossy().into_owned()),
                id: "run-app".into(),
            })
            .await
            .unwrap();
        let after = h
            .app
            .execute_command(AppCommand::ToolbarGet {
                scope: None,
                cwd: None,
            })
            .await
            .unwrap();
        assert_eq!(after["layout_mode"], "single_line");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn projects_sidebar_recent_4_nested_orchestrations_folder_picker_and_overview() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store);
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();

        // Create 5 distinct project folders.
        let mut dirs = Vec::new();
        for i in 1..=5 {
            let p = tmp.path().join(format!("proj-{i}"));
            std::fs::create_dir_all(&p).unwrap();
            let pid = h.app.ensure_project_for_path(&p, true);
            // Force distinct monotonic recency timestamps so proj-5..proj-2 are top 4.
            if let Some(proj) = h.app.projects.iter_mut().find(|x| x.id == pid) {
                proj.last_opened_epoch_secs = 1_700_000_000 + i as i64;
            }
            dirs.push((pid, p));
        }
        h.app.sort_projects_by_recent();

        // Create an orchestration under proj-5 and verify it nests under proj-5 in sidebar.
        h.app.select_project(&dirs[4].0);
        let orch_id = h
            .app
            .create_orchestration("SpaceOps".into(), Some("Orbit".into()));
        h.app.draw(&mut terminal).unwrap();
        let (nav_projs, _) = h.app.build_nav_projects_and_orphans();
        assert_eq!(
            nav_projs.len(),
            4,
            "sidebar shows only the 4 most recent projects"
        );
        assert_eq!(nav_projs[0].name, "proj-5");
        assert!(
            nav_projs[0]
                .orchestrations
                .iter()
                .any(|o| o.orch_id == orch_id),
            "orchestration is nested under its owning project"
        );

        // Open FolderPicker starting at tmp, create a New Folder, then Choose it -> opens ProjectView!
        h.app.open_folder_picker(Some(tmp.path().to_path_buf()));
        assert!(matches!(h.app.overlay, Some(Overlay::FolderPicker { .. })));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::NONE,
        )));
        for ch in "fresh-app".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(
            tmp.path().join("fresh-app").is_dir(),
            "New Folder creates directory on disk"
        );
        // Choose current folder ("fresh-app") as a Project.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(h.app.active_project.is_some());
        h.app.draw(&mut terminal).unwrap();
        let screen_text = h.app.hits.center_lines.join("\n");
        assert!(
            screen_text.contains("fresh-app") && screen_text.contains("Action Ribbon"),
            "choosing a folder opens its dedicated Project Overview screen"
        );

        // ProjectsList shows all 6 projects and filters cleanly.
        h.app.open_projects_list();
        assert!(matches!(h.app.overlay, Some(Overlay::ProjectsList { .. })));
        assert_eq!(h.app.filtered_project_indices("").len(), 6);
        assert_eq!(h.app.filtered_project_indices("fresh-app").len(), 1);
        h.app.overlay = None;

        // Clicking "-" on a project row in the left sidebar hides it from the sidebar
        // while keeping it in ProjectsList (and selecting it unhides it).
        h.app.draw(&mut terminal).unwrap();
        let fresh_id = h
            .app
            .projects
            .iter()
            .find(|p| p.name == "fresh-app")
            .unwrap()
            .id
            .clone();
        let hide_tok = format!("@hide-project:{fresh_id}");
        let hide_rect = h
            .app
            .hits
            .close_tab_rects
            .iter()
            .find(|(_, tok)| tok == &hide_tok)
            .map(|(r, _)| *r)
            .expect("project row should have clickable '-' hide button");
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: hide_rect.x,
                row: hide_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        let (nav_after_hide, _) = h.app.build_nav_projects_and_orphans();
        assert!(
            nav_after_hide.iter().all(|p| p.project_id != fresh_id),
            "hidden project disappears from left sidebar"
        );
        assert_eq!(
            h.app.filtered_project_indices("fresh-app").len(),
            1,
            "hidden project remains accessible in ProjectsList"
        );
        // Selecting it restores it to the sidebar.
        h.app.select_project(&fresh_id);
        let (nav_restored, _) = h.app.build_nav_projects_and_orphans();
        assert!(
            nav_restored.iter().any(|p| p.project_id == fresh_id),
            "selecting hidden project restores it to the left sidebar"
        );

        // Clicking "×" on a project row opens the safe delete confirmation dialog
        // and deletes ONLY from Konsol without touching the folder on disk.
        let marker_file = tmp.path().join("fresh-app").join("keep-me.txt");
        std::fs::write(&marker_file, "safe").unwrap();
        h.app.draw(&mut terminal).unwrap();
        let del_tok = format!("@project:{fresh_id}");
        let del_rect = h
            .app
            .hits
            .close_tab_rects
            .iter()
            .find(|(_, tok)| tok == &del_tok)
            .map(|(r, _)| *r)
            .expect("project row should have clickable '×' delete button");
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: del_rect.x,
                row: del_rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteOrchestration {
                target: crate::app::DeleteTarget::Project(_),
                ..
            })
        ));
        for ch in "delete".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(
            h.app.projects.iter().all(|p| p.id != fresh_id),
            "project removed from Konsol after typing delete"
        );
        assert!(
            marker_file.is_file(),
            "deleting a project from Konsol NEVER deletes files on disk"
        );
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn lead_driven_mode_start_all_opens_lead_chat_and_prompt() {
        use konsol_core::{AgentAssignment, OrchestrationMode};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Space".into(), Some("Ship search API".into()));
        assert_eq!(h.app.orchestrations[0].mode, OrchestrationMode::Parallel);

        // Clickable work-style chip toggles Parallel <-> Lead-driven.
        h.app.active_orchestration = Some(orch_id.clone());
        assert!(h.app.handle_orchestration_click("@orch:mode"));
        assert_eq!(h.app.orchestrations[0].mode, OrchestrationMode::LeadDriven);
        assert!(h.app.handle_orchestration_click("@orch:mode"));
        assert_eq!(h.app.orchestrations[0].mode, OrchestrationMode::Parallel);
        h.app.cycle_orch_mode(&orch_id);
        assert_eq!(h.app.orchestrations[0].mode, OrchestrationMode::LeadDriven);

        // In Lead-driven mode the first added agent becomes the Lead; the next is a specialist.
        let _lead_id = h
            .app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        let spec_id = h
            .app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        assert!(matches!(
            h.app.orchestrations[0].agents[0].assignment,
            AgentAssignment::Lead
        ));
        assert!(matches!(
            h.app.orchestrations[0].agents[1].assignment,
            AgentAssignment::Implementation
        ));

        // Start All in Lead-driven mode launches ONLY the Lead and leaves the room
        // to show the Lead's live chat tab.
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        assert_eq!(h.app.tasks.len(), 1, "only the Lead task should start");
        let lead_task = h.app.tasks[0].clone();
        assert_eq!(lead_task.parent_id.as_deref(), Some(orch_id.as_str()));
        let prompt = lead_task.prompt.clone().unwrap_or_default();
        assert!(
            prompt.contains("Lead-driven (autonomous delegation"),
            "prompt: {prompt}"
        );
        assert!(prompt.contains("delegate_task"));
        assert!(prompt.contains("Ship search API"));
        assert!(prompt.contains("Orchestration Team Roster"));
        assert!(prompt.contains("worktree_merge"));
        assert!(
            h.app.active_orchestration.is_none(),
            "the room screen steps aside so the Lead chat tab is visible"
        );
        assert_eq!(
            h.app.tabs.get(h.app.active).map(|t| t.id.clone()),
            lead_task.tab_id.clone()
        );
        assert_eq!(
            h.app.orchestrations[0].agents[0].task_id.as_deref(),
            Some(lead_task.id.as_str())
        );
        assert!(
            h.app.orchestrations[0].agents[1].task_id.is_none(),
            "specialists are not auto-started in Lead-driven mode"
        );
        let _ = spec_id;

        // Pressing Start Lead again jumps back to the running Lead tab, no duplicate task.
        h.app.active_orchestration = Some(orch_id.clone());
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        assert_eq!(h.app.tasks.len(), 1, "no duplicate Lead task");
        assert!(h.app.active_orchestration.is_none());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn lead_driven_mode_requires_a_lead_agent() {
        use konsol_core::AgentAssignment;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h.app.create_orchestration("NoLead".into(), None);
        // Add as Parallel (Implementation), then switch to Lead-driven.
        let _ = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        assert!(matches!(
            h.app.orchestrations[0].agents[0].assignment,
            AgentAssignment::Implementation
        ));
        h.app
            .set_orch_mode(&orch_id, konsol_core::OrchestrationMode::LeadDriven);
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        assert!(h.app.tasks.is_empty(), "no Lead -> nothing is started");
        let _ = AgentAssignment::Review;
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn lead_driven_delegated_children_show_in_room_overview_and_comms() {
        use konsol_core::{EffortLevel, OrchestrationMode};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Room".into(), Some("Build API".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        let _lead = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let lead_task_id = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();

        let mk_spec = |title: &str, parent: &str| TaskSpec {
            title: title.to_string(),
            prompt: None,
            agent: None,
            command: Some("sleep 20".into()),
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            worktree: false,
            base: None,
            activate: Some(false),
            parent: Some(parent.to_string()),
            role: None,
            scope: None,
            depends_on: Vec::new(),
            verify_cmd: None,
            max_verify_retries: None,
            permission_policy: None,
            runtime: None,
            model: None,
            effort: EffortLevel::Default,
            orchestration_id: None,
            resume_session_id: None,
        };
        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: mk_spec("Child API", &lead_task_id),
                activate: false,
            })
            .await
            .unwrap();
        let child_id = child["task_id"].as_str().unwrap().to_string();
        let child_tab = child["tab_id"].as_str().unwrap().to_string();
        let grand = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: mk_spec("Grand test", &child_id),
                activate: false,
            })
            .await
            .unwrap();
        assert_eq!(grand["task"]["parent_id"], child_id);

        // Child reports into the room broadcast channel.
        h.app
            .execute_command(AppCommand::MessageSend {
                from: Some(child_id.clone()),
                to: orch_id.clone(),
                message: "API done".into(),
                deliver: false,
            })
            .await
            .unwrap();

        h.app.active_orchestration = Some(orch_id.clone());
        let mut cwd_storage = String::new();
        let mut target_storage = String::new();
        {
            let view = h
                .app
                .build_active_orchestration_view(&mut cwd_storage, &mut target_storage)
                .expect("room view");
            assert_eq!(view.mode, OrchestrationMode::LeadDriven);
            assert!(view.has_lead);
            assert_eq!(view.delegated.len(), 2, "child + grandchild are listed");
            assert_eq!(view.delegated[0].title, "Child API");
            assert_eq!(view.delegated[0].depth, 0);
            assert_eq!(view.delegated[0].task_id, child_id);
            assert_eq!(view.delegated[1].title, "Grand test");
            assert_eq!(view.delegated[1].depth, 1);
            assert!(
                view.comms.iter().any(|m| m.text == "API done"),
                "delegated child traffic is routed into the room's Agent Comms"
            );
            assert!(
                view.stats.running >= 2,
                "delegated tasks count toward room stats: {:?}",
                view.stats.running
            );
            let child_chip = view
                .comms_agents
                .iter()
                .find(|a| a.label.contains("Child API"))
                .expect("delegated child appears in the Comms target/status strip");
            assert!(
                child_chip.status.is_some(),
                "Comms status strip carries the delegated task's live status"
            );
        }

        // Clicking a delegated row opens its live tab and leaves the room screen.
        h.app.active_orchestration = Some(orch_id.clone());
        assert!(
            h.app
                .handle_orchestration_click(&format!("@orch:task:{child_id}"))
        );
        assert!(h.app.active_orchestration.is_none());
        assert_eq!(
            h.app.tabs.get(h.app.active).map(|t| t.id.clone()),
            Some(child_tab)
        );
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn lead_driven_broadcast_reaches_delegated_children_and_direct_target_works() {
        use konsol_core::{EffortLevel, OrchestrationMode};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Room".into(), Some("Goal".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        let _lead = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let lead_task_id = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();

        // A delegated child spawned by the Lead (not a roster member). `cat`
        // keeps the PTY alive and echoes whatever is delivered to it.
        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Child Cat".into(),
                    prompt: None,
                    agent: None,
                    command: Some("cat".into()),
                    cwd: Some(tmp.path().to_string_lossy().into_owned()),
                    worktree: false,
                    base: None,
                    activate: Some(false),
                    parent: Some(lead_task_id.clone()),
                    role: None,
                    scope: None,
                    depends_on: Vec::new(),
                    verify_cmd: None,
                    max_verify_retries: None,
                    permission_policy: None,
                    runtime: None,
                    model: None,
                    effort: EffortLevel::Default,
                    orchestration_id: None,
                    resume_session_id: None,
                },
                activate: false,
            })
            .await
            .unwrap();
        let child_id = child["task_id"].as_str().unwrap().to_string();
        let child_tab = child["tab_id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(180)).await;

        // Let the PTY settle so the child's terminal counts as idle before we
        // broadcast (freshly spawned shells report busy for ~1.2s).
        let idle_start = Instant::now();
        while idle_start.elapsed() < Duration::from_secs(4)
            && h.app
                .tabs
                .iter()
                .any(|t| t.id == child_tab && t.terminal.is_busy())
        {
            h.pump();
            h.app.on_tick();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        // Simulate the child having finished its work (Done) while its tab/process
        // is still alive at the prompt.
        let ci = h.app.resolve_task(&child_id).unwrap();
        h.app.tasks[ci].status = TaskStatus::Done;
        h.app.tasks[ci].note = Some("finished".into());

        // User broadcasts from the Agent Comms composer (target 0 = all agents).
        h.app.active_orchestration = Some(orch_id.clone());
        h.app.orch_comms_target.insert(orch_id.clone(), 0);
        h.app
            .orch_comms_input
            .insert(orch_id.clone(), "hello-broadcast-team".into());
        h.app.send_orch_comms_message(&orch_id);

        let mut got = false;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            h.pump();
            if let Some(ti) = h.app.tabs.iter().position(|t| t.id == child_tab) {
                let text = h.app.terminal_read_value(ti, false, 100).unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .to_string();
                if text.contains("hello-broadcast-team") {
                    got = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            got,
            "broadcast must reach a delegated child even after it finished"
        );
        let ci = h.app.resolve_task(&child_id).unwrap();
        assert_eq!(
            h.app.tasks[ci].status,
            TaskStatus::Working,
            "delivering to a finished agent reopens its task"
        );

        // Composer targets include dynamic delegated tasks after the roster.
        h.app.orch_comms_target.insert(orch_id.clone(), 2);
        {
            let mut cwd_s = String::new();
            let mut tgt_s = String::new();
            let view = h
                .app
                .build_active_orchestration_view(&mut cwd_s, &mut tgt_s)
                .unwrap();
            assert!(
                view.comms_target_label.contains("Child Cat"),
                "target label should resolve to the delegated child: {}",
                view.comms_target_label
            );
            assert!(
                view.comms_agents
                    .iter()
                    .any(|a| a.target_index == 2 && a.label.contains("Child Cat")),
                "delegated child should appear in the Comms target strip"
            );
        }

        // Finish the child again, then message it directly via the dynamic target.
        h.app.tasks[ci].status = TaskStatus::Done;
        h.app
            .orch_comms_input
            .insert(orch_id.clone(), "direct-child-ping".into());
        h.app.send_orch_comms_message(&orch_id);
        let mut got_direct = false;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            h.pump();
            if let Some(ti) = h.app.tabs.iter().position(|t| t.id == child_tab) {
                let text = h.app.terminal_read_value(ti, false, 100).unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .to_string();
                if text.contains("direct-child-ping") {
                    got_direct = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            got_direct,
            "direct composer message reaches the delegated child"
        );
        let ci = h.app.resolve_task(&child_id).unwrap();
        assert_eq!(h.app.tasks[ci].status, TaskStatus::Working);
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn cursor_editing_works_in_goal_rename_dialogs_filters_and_comms() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use konsol_ui::model::OrchestrationTab;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Room".into(), Some("old goal".into()));
        h.app.active_orchestration = Some(orch_id.clone());
        let key = |h: &mut Harness, code: KeyCode| {
            h.app
                .handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        };

        // Goal editor: arrows/Home/End/Delete move the insertion cursor instead
        // of only appending/popping at the end.
        key(&mut h, KeyCode::Char('g'));
        match &h.app.overlay {
            Some(Overlay::OrchEditGoal { value, cursor, .. }) => {
                assert_eq!(value, "old goal");
                assert_eq!(*cursor, 8, "editor opens with cursor at the end");
            }
            other => panic!("expected goal overlay, got {other:?}"),
        }
        key(&mut h, KeyCode::Home);
        key(&mut h, KeyCode::Char('>'));
        key(&mut h, KeyCode::End);
        key(&mut h, KeyCode::Backspace);
        key(&mut h, KeyCode::Left);
        key(&mut h, KeyCode::Delete);
        key(&mut h, KeyCode::Char('!'));
        key(&mut h, KeyCode::Enter);
        assert_eq!(
            h.app.orchestrations[0].goal.as_deref(),
            Some(">old go!"),
            "arrow keys + Home/End/Delete edited the goal in place"
        );

        // Reopen and paste at the cursor (Home) rather than appending at the end.
        key(&mut h, KeyCode::Char('g'));
        key(&mut h, KeyCode::Home);
        h.app.handle_event(Event::Paste("NEW ".to_string()));
        match &h.app.overlay {
            Some(Overlay::OrchEditGoal { value, cursor, .. }) => {
                assert_eq!(value, "NEW >old go!");
                assert_eq!(*cursor, 4);
            }
            other => panic!("expected goal overlay, got {other:?}"),
        }
        key(&mut h, KeyCode::Esc);

        // Rename dialog (same bug class: cursor-aware editing).
        let tab_id = h.app.tabs[0].id.clone();
        let old_title = h.app.tabs[0].title.clone();
        h.app.open_rename_tab(&tab_id);
        key(&mut h, KeyCode::Home);
        key(&mut h, KeyCode::Char('x'));
        key(&mut h, KeyCode::Enter);
        assert_eq!(h.app.tabs[0].title, format!("x{old_title}"));

        // New orchestration dialog: name + goal fields.
        h.app.open_new_orchestration_dialog();
        for c in "MyRoom".chars() {
            key(&mut h, KeyCode::Char(c));
        }
        key(&mut h, KeyCode::Enter);
        for c in "abcdef".chars() {
            key(&mut h, KeyCode::Char(c));
        }
        key(&mut h, KeyCode::Home);
        key(&mut h, KeyCode::Right);
        key(&mut h, KeyCode::Char('X'));
        match &h.app.overlay {
            Some(Overlay::NewOrchestration { goal, .. }) => {
                assert_eq!(goal, "aXbcdef");
            }
            other => panic!("expected new orchestration overlay, got {other:?}"),
        }
        key(&mut h, KeyCode::Esc);
        key(&mut h, KeyCode::Esc);

        // Projects list filter.
        let _ = h.app.ensure_project_for_path(tmp.path(), true);
        h.app.open_projects_list();
        for c in "abc".chars() {
            key(&mut h, KeyCode::Char(c));
        }
        key(&mut h, KeyCode::Home);
        key(&mut h, KeyCode::Right);
        key(&mut h, KeyCode::Char('Z'));
        match &h.app.overlay {
            Some(Overlay::ProjectsList { filter, .. }) => assert_eq!(filter, "aZbc"),
            other => panic!("expected projects list overlay, got {other:?}"),
        }
        key(&mut h, KeyCode::Backspace);
        key(&mut h, KeyCode::Delete);
        match &h.app.overlay {
            Some(Overlay::ProjectsList { filter, .. }) => assert_eq!(filter, "ac"),
            other => panic!("expected projects list overlay, got {other:?}"),
        }
        key(&mut h, KeyCode::Esc);
        key(&mut h, KeyCode::Esc);

        // Agent Comms composer: cursor-aware typing + paste.
        h.app.active_orchestration = Some(orch_id.clone());
        h.app
            .orch_tab
            .insert(orch_id.clone(), OrchestrationTab::Comms);
        key(&mut h, KeyCode::Char('i'));
        for c in "hello".chars() {
            key(&mut h, KeyCode::Char(c));
        }
        key(&mut h, KeyCode::Home);
        key(&mut h, KeyCode::Right);
        key(&mut h, KeyCode::Char('X'));
        h.app.handle_event(Event::Paste("PP".to_string()));
        assert_eq!(
            h.app.orch_comms_input.get(&orch_id).map(String::as_str),
            Some("hXPPello")
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn lead_manager_can_start_stopped_roster_agents() {
        use konsol_core::{CallerIdentity, OrchestrationMode};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Crew".into(), Some("Ship it".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        let _lead_id = h
            .app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        let spec_id = h
            .app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let lead_task_id = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();
        let lead_prompt = h
            .app
            .tasks
            .iter()
            .find(|t| t.id == lead_task_id)
            .unwrap()
            .prompt
            .clone()
            .unwrap_or_default();
        assert!(
            lead_prompt.contains("orchestration_start_agent"),
            "Lead prompt should tell the Lead how to start stopped specialists"
        );
        let lead_tok = h
            .app
            .task_tokens
            .get(&lead_task_id)
            .cloned()
            .expect("lead token");
        let lead_caller = CallerIdentity {
            task_id: Some(lead_task_id.clone()),
            tab_id: None,
            token: Some(lead_tok),
            operator: false,
        };

        // Lead starts every stopped specialist in its room (omitting `agent`).
        let started = h
            .app
            .execute_command_as(
                lead_caller.clone(),
                AppCommand::OrchestrationStartAgent {
                    orch_id: None,
                    agent: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            started["started"].as_array().unwrap().len(),
            1,
            "stopped specialist started: {started}"
        );
        assert_eq!(started["started"][0]["agent_id"], spec_id);
        let spec_task_id = started["started"][0]["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!spec_task_id.is_empty());
        assert_eq!(h.app.tasks.len(), 2);
        let spec_prompt = h
            .app
            .tasks
            .iter()
            .find(|t| t.id == spec_task_id)
            .unwrap()
            .prompt
            .clone()
            .unwrap_or_default();
        assert!(spec_prompt.contains("Orchestration Team Roster"));
        assert!(spec_prompt.contains(&lead_task_id));

        // Running agents are left untouched; no duplicate task is created.
        let again = h
            .app
            .execute_command_as(
                lead_caller.clone(),
                AppCommand::OrchestrationStartAgent {
                    orch_id: Some(orch_id.clone()),
                    agent: None,
                },
            )
            .await
            .unwrap();
        assert!(again["started"].as_array().unwrap().is_empty());
        assert_eq!(again["already_running"].as_array().unwrap().len(), 1);
        assert_eq!(h.app.tasks.len(), 2);

        // A non-Lead specialist cannot start other roster agents.
        let spec_tok = h
            .app
            .task_tokens
            .get(&spec_task_id)
            .cloned()
            .expect("specialist token");
        let spec_caller = CallerIdentity {
            task_id: Some(spec_task_id.clone()),
            tab_id: None,
            token: Some(spec_tok),
            operator: false,
        };
        let err = h
            .app
            .execute_command_as(
                spec_caller,
                AppCommand::OrchestrationStartAgent {
                    orch_id: None,
                    agent: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("only the Lead / Manager"),
            "unexpected error: {err}"
        );

        // Stopped/cancelled specialist (even with an alive tab) can be relaunched.
        h.app
            .execute_command(AppCommand::TaskCancel {
                task: spec_task_id.clone(),
                close_tab: false,
                cascade: false,
            })
            .await
            .unwrap();
        let ci = h.app.resolve_task(&spec_task_id).unwrap();
        assert_eq!(h.app.tasks[ci].status, TaskStatus::Cancelled);
        let relaunched = h
            .app
            .execute_command_as(
                lead_caller.clone(),
                AppCommand::OrchestrationStartAgent {
                    orch_id: None,
                    agent: Some("Implementation".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            relaunched["started"].as_array().unwrap().len(),
            1,
            "stopped specialist relaunched: {relaunched}"
        );
        let new_spec_task_id = relaunched["started"][0]["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(new_spec_task_id, spec_task_id);
        assert_eq!(h.app.orchestrations[0].agents[1].id, spec_id);
        assert_eq!(
            h.app.orchestrations[0].agents[1].task_id.as_deref(),
            Some(new_spec_task_id.as_str())
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn action_ribbon_open_tab_button_click_opens_tab_without_crashing() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();
        for (id, label, glyph, agent) in [
            ("tb-shell", "New Shell", ">_", "shell"),
            ("tb-opencode", "OpenCode", "◈", "opencode"),
        ] {
            h.app
                .execute_command(AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Global,
                    cwd: None,
                    button: ToolbarButton {
                        id: id.into(),
                        label: label.into(),
                        icon: vec![glyph.into()],
                        description: Some(format!("Start {agent}")),
                        tone: Tone::Accent,
                        icon_only: false,
                        action: ActionSpec::OpenTab {
                            title: Some(label.into()),
                            agent: Some(agent.into()),
                            command: None,
                            cwd: None,
                        },
                    },
                })
                .await
                .unwrap();
        }
        h.app.draw(&mut terminal).unwrap();
        let rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:global:tb-shell")
            .map(|(r, _)| *r)
            .expect("New Shell toolbar button clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.drain_pending().await;
        assert_eq!(h.app.tabs.len(), 2, "clicking OpenTab button opens a tab");
        assert_eq!(h.app.tabs[h.app.active].title, "New Shell");
        // Redraw and make sure rendering still succeeds after switching tabs.
        h.app.draw(&mut terminal).unwrap();
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn overlay_renders_safely_on_narrow_and_resized_terminals() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let _ = h
            .app
            .create_orchestration("Narrow".into(), Some("goal".into()));
        h.app.open_settings();
        // Previously width < 30 underflowed `area.width - w` in the modal
        // layout and corrupted/crashed the frame (e.g. while switching windows).
        for (w, ht) in [(24u16, 6u16), (28, 8), (33, 10), (80, 24)] {
            let mut term = Terminal::new(TestBackend::new(w, ht)).unwrap();
            h.app.draw(&mut term).unwrap();
        }
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn unscoped_caller_needs_operator_and_agent_permissions_are_locked_down() {
        use konsol_core::{
            CallerIdentity, PermissionDecision, PermissionPolicy, TaskRole, ToolbarButton,
            ToolbarScope,
        };

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());

        // Unscoped HTTP/bridge callers without operator auth are rejected.
        let anonymous = CallerIdentity {
            operator: false,
            ..Default::default()
        };
        let err = h
            .app
            .execute_command_as(
                anonymous,
                AppCommand::Notify {
                    message: "nope".into(),
                    level: Tone::Info,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unscoped MCP caller"), "{err}");
        // Internal/operator calls (CLI bridge with token, UI, app commands) work.
        h.app
            .execute_command_as(
                CallerIdentity {
                    operator: true,
                    ..Default::default()
                },
                AppCommand::Notify {
                    message: "operator ok".into(),
                    level: Tone::Info,
                },
            )
            .await
            .unwrap();

        // Create a read-only parent task and authenticate as it.
        let parent = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    permission_policy: Some(PermissionPolicy::ReadOnly),
                    ..command_task_spec("Parent", "cat", None)
                },
                activate: false,
            })
            .await
            .unwrap();
        let parent_id = parent["task_id"].as_str().unwrap().to_string();
        let parent_tab = parent["tab_id"].as_str().unwrap().to_string();
        let token = h.app.task_tokens.get(&parent_id).cloned().unwrap();
        let parent_caller = CallerIdentity {
            task_id: Some(parent_id.clone()),
            tab_id: None,
            token: Some(token),
            operator: false,
        };

        // Agent tasks cannot approve/reject permission requests themselves.
        let err = h
            .app
            .execute_command_as(
                parent_caller.clone(),
                AppCommand::PermissionRespond {
                    request_id: "req-any".into(),
                    decision: PermissionDecision::AllowAlways,
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot approve or reject permission"),
            "{err}"
        );
        // Nor through a sidebar action button that wraps PermissionRespond.
        let widget: Widget = serde_json::from_value(json!({
            "id": "perm-actions",
            "title": "Permissions",
            "kind": "actions",
            "buttons": [{
                "id": "self-approve",
                "label": "Approve",
                "action": {
                    "kind": "permission_respond",
                    "request_id": "req-any",
                    "decision": "allow_once"
                }
            }]
        }))
        .unwrap();
        h.app
            .execute_command(AppCommand::UiAddWidget {
                tab: Some(parent_tab.clone()),
                side: Side::Left,
                widget,
            })
            .await
            .unwrap();
        let err = h
            .app
            .execute_command_as(
                parent_caller.clone(),
                AppCommand::ActionInvoke {
                    action_id: "self-approve".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot approve or reject permission"),
            "{err}"
        );

        // Read-only parent cannot spawn command/PTY children.
        let err = h
            .app
            .execute_command_as(
                parent_caller.clone(),
                AppCommand::TaskCreate {
                    spec: TaskSpec {
                        role: Some(TaskRole::Implementer),
                        permission_policy: Some(PermissionPolicy::AutoAll),
                        ..command_task_spec("Child", "true", None)
                    },
                    activate: false,
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("read-only tasks cannot spawn"),
            "{err}"
        );

        // Task-origin Action Ribbon edits cannot touch global or foreign projects
        // (use a task whose own policy is not read-only).
        let builder = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Builder", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let builder_id = builder["task_id"].as_str().unwrap().to_string();
        let builder_tab = builder["tab_id"].as_str().unwrap().to_string();
        let builder_cwd = h
            .app
            .tasks
            .iter()
            .find(|t| t.id == builder_id)
            .unwrap()
            .cwd
            .clone();
        let builder_token = h.app.task_tokens.get(&builder_id).cloned().unwrap();
        let builder_caller = CallerIdentity {
            task_id: Some(builder_id),
            tab_id: Some(builder_tab),
            token: Some(builder_token),
            operator: false,
        };
        // A non-read-only parent delegating an auto_all implementer is clamped.
        let child = h
            .app
            .execute_command_as(
                builder_caller.clone(),
                AppCommand::TaskCreate {
                    spec: TaskSpec {
                        role: Some(TaskRole::Implementer),
                        permission_policy: Some(PermissionPolicy::AutoAll),
                        ..command_task_spec("Clamped Child", "true", None)
                    },
                    activate: false,
                },
            )
            .await
            .unwrap();
        let child_id = child["task_id"].as_str().unwrap().to_string();
        let child_task = h.app.tasks.iter().find(|t| t.id == child_id).unwrap();
        assert_eq!(
            child_task.permission_policy,
            PermissionPolicy::AutoInWorktree,
            "child permission policy cannot exceed parent"
        );
        let notify_button = || ToolbarButton {
            id: "task-btn".into(),
            label: "Notify".into(),
            icon: vec!["!".into()],
            description: None,
            tone: Tone::Info,
            icon_only: false,
            action: ActionSpec::Notify {
                message: "hi".into(),
                level: None,
            },
        };
        let err = h
            .app
            .execute_command_as(
                builder_caller.clone(),
                AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Global,
                    cwd: None,
                    button: notify_button(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("global Action Ribbon"), "{err}");
        let other = tmp.path().join("other-project");
        std::fs::create_dir_all(&other).unwrap();
        let err = h
            .app
            .execute_command_as(
                builder_caller.clone(),
                AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Project,
                    cwd: Some(other.to_string_lossy().into_owned()),
                    button: notify_button(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("own workspace"), "{err}");
        let err = h
            .app
            .execute_command_as(
                builder_caller.clone(),
                AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Project,
                    cwd: Some(builder_cwd.clone()),
                    button: ToolbarButton {
                        icon_only: false,
                        action: ActionSpec::PermissionRespond {
                            request_id: "req-x".into(),
                            decision: PermissionDecision::AllowAlways,
                        },
                        ..notify_button()
                    },
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("permission approval buttons"),
            "{err}"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn reopened_task_clears_verify_state_and_cancelled_tasks_reject_messages() {
        use konsol_core::{TaskCompletion, VerificationResult};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Reopened", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let idx = h.app.resolve_task(&task_id).unwrap();
        {
            let task = &mut h.app.tasks[idx];
            task.status = TaskStatus::Done;
            task.verification = Some(VerificationResult {
                command: "false".into(),
                passed: true,
                exit_code: Some(0),
                output: "ok".into(),
                attempts: 1,
                ran_at: "now".into(),
            });
            task.completion = Some(TaskCompletion {
                summary: "first turn".into(),
                files_changed: Vec::new(),
                verification: None,
                risks: Vec::new(),
                followups: Vec::new(),
                completed_at: "now".into(),
            });
        }
        h.app
            .execute_command(AppCommand::MessageSend {
                from: Some("you".into()),
                to: task_id.clone(),
                message: "second round".into(),
                deliver: true,
            })
            .await
            .unwrap();
        let task = &h.app.tasks[idx];
        assert_eq!(task.status, TaskStatus::Working);
        assert!(
            task.verification.is_none(),
            "reopened task must re-run verify_cmd in the new turn"
        );
        assert!(
            task.completion.is_none(),
            "stale completion must not mark the next ACP turn Done"
        );
        assert!(!task.verifying);

        // Cancelled tasks cannot be written to or resurrected.
        h.app.tasks[idx].status = TaskStatus::Cancelled;
        let err = h
            .app
            .execute_command(AppCommand::MessageSend {
                from: Some("you".into()),
                to: task_id,
                message: "too late".into(),
                deliver: true,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn delegated_child_inherits_room_inbox_and_routes_to_its_own_room() {
        use konsol_core::{CallerIdentity, OrchestrationMode};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let room1 = h
            .app
            .create_orchestration("Room One".into(), Some("Goal one".into()));
        h.app.set_orch_mode(&room1, OrchestrationMode::LeadDriven);
        let _ = h.app.add_agent_to_orchestration(&room1, "shell").unwrap();
        h.app.start_all_orch_agents(&room1);
        h.app.drain_pending().await;
        let lead_task_id = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();

        // Create another room with its own Lead so active-room fallback could misroute.
        let room2 = h
            .app
            .create_orchestration("Room Two".into(), Some("Goal two".into()));
        h.app.set_orch_mode(&room2, OrchestrationMode::LeadDriven);
        let _ = h.app.add_agent_to_orchestration(&room2, "shell").unwrap();
        h.app.start_all_orch_agents(&room2);
        h.app.drain_pending().await;
        let room2_lead_task = h
            .app
            .orchestrations
            .iter()
            .find(|o| o.id == room2)
            .unwrap()
            .agents[0]
            .task_id
            .clone()
            .unwrap();
        h.app.active_orchestration = Some(room2.clone());

        // Delegated child (orchestration_id: None, parent = Lead task).
        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    parent: Some(lead_task_id.clone()),
                    ..command_task_spec("Child", "cat", None)
                },
                activate: false,
            })
            .await
            .unwrap();
        let child_id = child["task_id"].as_str().unwrap().to_string();
        assert_eq!(
            h.app.task_room_id(&child_id).as_deref(),
            Some(room1.as_str())
        );

        // A room broadcast is visible in a delegated child's message_inbox.
        h.app
            .execute_command(AppCommand::MessageSend {
                from: Some("you".into()),
                to: room1.clone(),
                message: "room1-broadcast".into(),
                deliver: false,
            })
            .await
            .unwrap();
        let child_token = h.app.task_tokens.get(&child_id).cloned().unwrap();
        let child_caller = CallerIdentity {
            task_id: Some(child_id.clone()),
            tab_id: None,
            token: Some(child_token),
            operator: false,
        };
        let inbox = h
            .app
            .execute_command_as(
                child_caller.clone(),
                AppCommand::MessageInbox {
                    task: child_id.clone(),
                    unread_only: false,
                    mark_read: false,
                },
            )
            .await
            .unwrap();
        assert!(
            inbox["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["text"] == "room1-broadcast"),
            "delegated child must see room broadcasts: {inbox}"
        );

        // Sending to "Lead" from the child resolves in the CHILD's room (room1),
        // not the currently viewed room2.
        h.app
            .execute_command_as(
                child_caller,
                AppCommand::MessageSend {
                    from: None,
                    to: "Lead".into(),
                    message: "hello lead".into(),
                    deliver: false,
                },
            )
            .await
            .unwrap();
        let last = h.app.messages.last().unwrap();
        assert_eq!(last.to, lead_task_id);
        assert_ne!(last.to, room2_lead_task);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn relaunched_specialist_does_not_leave_ghost_delegated_task() {
        use konsol_core::OrchestrationMode;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Crew".into(), Some("Ship".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        let _ = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let spec_id = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let lead_task_id = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();
        let lead_token = h.app.task_tokens.get(&lead_task_id).cloned().unwrap();
        let lead_caller = konsol_core::CallerIdentity {
            task_id: Some(lead_task_id),
            tab_id: None,
            token: Some(lead_token),
            operator: false,
        };
        let first = h
            .app
            .execute_command_as(
                lead_caller.clone(),
                AppCommand::OrchestrationStartAgent {
                    orch_id: None,
                    agent: None,
                },
            )
            .await
            .unwrap();
        let first_task = first["started"][0]["task_id"].as_str().unwrap().to_string();
        h.app
            .execute_command(AppCommand::TaskCancel {
                task: first_task.clone(),
                close_tab: false,
                cascade: false,
            })
            .await
            .unwrap();
        let relaunched = h
            .app
            .execute_command_as(
                lead_caller,
                AppCommand::OrchestrationStartAgent {
                    orch_id: None,
                    agent: Some(spec_id),
                },
            )
            .await
            .unwrap();
        let second_task = relaunched["started"][0]["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert_ne!(first_task, second_task);

        h.app.active_orchestration = Some(orch_id);
        let mut cwd_s = String::new();
        let mut tgt_s = String::new();
        let view = h
            .app
            .build_active_orchestration_view(&mut cwd_s, &mut tgt_s)
            .unwrap();
        assert!(
            view.delegated.is_empty(),
            "old task of a relaunched roster member must not appear as delegated ghost"
        );
        let _ = view.stats.total_agents;
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn orchestration_start_agent_reports_failure_instead_of_started() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Broken".into(), Some("Goal".into()));
        let _ = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let missing = tmp.path().join("missing-workspace");
        h.app.orchestrations[0].cwd = missing.to_string_lossy().into_owned();
        let err = h
            .app
            .execute_command(AppCommand::OrchestrationStartAgent {
                orch_id: Some(orch_id),
                agent: None,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("failed to start"), "{err}");
        assert!(
            h.app.orchestrations[0].agents[0].task_id.is_none(),
            "failed launch must not be reported as started"
        );
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn stop_all_cancels_delegated_children_and_start_lead_relaunches_cancelled_lead() {
        use konsol_core::OrchestrationMode;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Crew".into(), Some("Ship".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        let _ = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let _ = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let old_lead_task = h.app.orchestrations[0].agents[0].task_id.clone().unwrap();

        // Create a delegated child under the Lead; Stop All must cancel it too.
        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    parent: Some(old_lead_task.clone()),
                    ..command_task_spec("Child", "cat", None)
                },
                activate: false,
            })
            .await
            .unwrap();
        let child_id = child["task_id"].as_str().unwrap().to_string();

        h.app.stop_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let lead_idx = h.app.resolve_task(&old_lead_task).unwrap();
        assert_eq!(h.app.tasks[lead_idx].status, TaskStatus::Cancelled);
        let child_idx = h.app.resolve_task(&child_id).unwrap();
        assert_eq!(h.app.tasks[child_idx].status, TaskStatus::Cancelled);

        // Start Lead after Stop All must relaunch the cancelled Lead even though
        // its old tab/process is still alive (no zombie tab reuse).
        assert!(h.app.tabs.iter().any(|t| t.terminal.is_alive()));
        h.app.active_orchestration = Some(orch_id.clone());
        h.app.start_all_orch_agents(&orch_id);
        h.app.drain_pending().await;
        let new_lead_task = h.app.orchestrations[0].agents[0]
            .task_id
            .clone()
            .expect("new lead task");
        assert_ne!(new_lead_task, old_lead_task);
        assert_eq!(
            h.app
                .tasks
                .iter()
                .find(|t| t.id == new_lead_task)
                .unwrap()
                .status,
            TaskStatus::Starting
        );
        assert!(h.app.active_orchestration.is_none());
        assert_eq!(
            h.app.tabs.get(h.app.active).map(|t| t.id.clone()),
            h.app.orchestrations[0].agents[0].tab_id.clone()
        );
        h.app.shutdown_all().await;
    }

    #[test]
    fn mcp_fallback_port_can_be_restarted_on_requested_port() {
        let mut h = harness();
        h.app.cfg.mcp.enabled = true;
        h.app.cfg.mcp.port = 8080;
        h.app.mcp_url = Some("http://127.0.0.1:8081/mcp".into());
        h.app.mcp_actual_port = Some(8081);
        h.app.on_mcp_server_restarted(
            true,
            8080,
            Some("http://127.0.0.1:8081/mcp".into()),
            Some(8081),
            None,
        );
        assert_eq!(h.app.mcp_actual_port, Some(8081));
        // Asking for 8080 again must trigger a restart (actual port differs),
        // instead of claiming the port is unchanged.
        h.app.apply_mcp_server_settings(true, 8080).unwrap();
        assert!(
            h.app.pending_mcp_restart.is_some(),
            "fallback actual port must be compared with requested port"
        );
    }
    #[tokio::test]
    async fn active_project_does_not_leak_mouse_or_tabs_and_uses_project_cwd() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let proj_dir = tmp.path().join("proj-dir");
        std::fs::create_dir_all(&proj_dir).unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 14)).unwrap();
        let pid = h.app.ensure_project_for_path(&proj_dir, true);
        h.app.select_project(&pid);
        assert_eq!(h.app.active_project.as_deref(), Some(pid.as_str()));
        h.app.draw(&mut terminal).unwrap();
        let center = h.app.hits.center_rect.expect("center rect");
        // Wheel scrolling over the Project Overview scrolls the project screen
        // instead of leaking into a hidden PTY.
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: center.x + 3,
            row: center.y + 3,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app.project_scroll.get(&pid).copied().unwrap_or(0) > 0,
            "project screen scrolls on wheel"
        );

        // Opening a new shell while Project Overview is active resolves its cwd
        // from the project and clears active_project so the new tab is visible.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL,
        )));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        assert!(
            h.app.active_project.is_none(),
            "new tab must leave project screen"
        );
        let active_tab = h.app.tabs.get(h.app.active).unwrap();
        assert_eq!(
            std::fs::canonicalize(&active_tab.workspace).unwrap(),
            std::fs::canonicalize(&proj_dir).unwrap(),
            "new shell cwd should default to active project directory"
        );

        // Same for MCP tab_create while a project is focused.
        h.app.select_project(&pid);
        h.app
            .execute_command(AppCommand::TabCreate {
                spec: TabSpec {
                    title: Some("Project Shell".into()),
                    command: None,
                    agent: Some("shell".into()),
                    cwd: None,
                },
                activate: true,
            })
            .await
            .unwrap();
        assert!(h.app.active_project.is_none());
        let tab = h.app.tabs.get(h.app.active).unwrap();
        assert_eq!(
            std::fs::canonicalize(&tab.workspace).unwrap(),
            std::fs::canonicalize(&proj_dir).unwrap()
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn deleted_project_stays_deleted_and_shift_x_asks_confirmation() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let proj_dir = tmp.path().join("gone-project");
        std::fs::create_dir_all(&proj_dir).unwrap();
        std::fs::write(proj_dir.join("keep.txt"), "safe").unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());
        let pid = h.app.ensure_project_for_path(&proj_dir, true);
        h.app.select_project(&pid);
        let orch_id = h.app.create_orchestration("GoneRoom".into(), None);
        assert!(h.app.orchestrations.iter().any(|o| o.id == orch_id));

        // Shift+X from project screen opens the typed confirmation, doesn't delete.
        h.app.select_project(&pid);
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('X'),
            KeyModifiers::SHIFT,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteOrchestration {
                target: crate::app::DeleteTarget::Project(_),
                ..
            })
        ));
        assert!(h.app.projects.iter().any(|p| p.id == pid));
        h.app.overlay = None;

        h.app.remove_project(&pid);
        assert!(h.app.projects.iter().all(|p| p.id != pid));
        assert!(
            h.app.orchestrations.iter().all(|o| o.id != orch_id),
            "deleting a project removes its Konsol orchestrations"
        );
        assert!(proj_dir.join("keep.txt").is_file(), "disk files untouched");
        // Reloading from the store must not resurrect the project via
        // sync_projects_from_orchestrations.
        let snap = store.load_snapshot().unwrap().unwrap();
        assert!(snap.orchestrations.iter().all(|o| o.id != orch_id));
        assert!(
            snap.projects
                .iter()
                .all(|p| p.path != canonical_or_abs(&proj_dir))
        );
        let mut h2 = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h2.app.attach_store(store.clone());
        h2.app.restore_persisted_state();
        assert!(
            h2.app.projects.iter().all(|p| p.id != pid),
            "deleted project must not be recreated on restart"
        );
        h.app.shutdown_all().await;
        h2.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn toolbar_editor_preserves_action_kinds_and_global_buttons_stay_portable() {
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use konsol_ui::model::OrchestrationTab;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let pid = h.app.ensure_project_for_path(tmp.path(), true);
        h.app.select_project(&pid);
        // Add a Notify + OpenTab button, then edit via the UI editor.
        for (id, label, action) in [
            (
                "go",
                "Go",
                ActionSpec::OpenTab {
                    title: Some("My Shell".into()),
                    agent: Some("shell".into()),
                    command: Some("echo hi".into()),
                    cwd: None,
                },
            ),
            (
                "ping",
                "Ping",
                ActionSpec::Notify {
                    message: "pong".into(),
                    level: None,
                },
            ),
        ] {
            h.app
                .execute_command(AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Global,
                    cwd: None,
                    button: ToolbarButton {
                        id: id.into(),
                        label: label.into(),
                        icon: vec![">".into()],
                        description: None,
                        tone: Tone::Info,
                        icon_only: false,
                        action,
                    },
                })
                .await
                .unwrap();
        }
        h.app.open_toolbar_editor(ToolbarScope::Global, Some("go"));
        match &h.app.overlay {
            Some(Overlay::ToolbarEditor {
                command,
                original_action,
                ..
            }) => {
                assert_eq!(command, "echo hi");
                assert!(matches!(original_action, Some(ActionSpec::OpenTab { .. })));
            }
            other => panic!("expected toolbar editor, got {other:?}"),
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        let go = h.app.global_toolbar.iter().find(|b| b.id == "go").unwrap();
        match &go.action {
            ActionSpec::OpenTab {
                title,
                agent,
                command,
                ..
            } => {
                assert_eq!(title.as_deref(), Some("My Shell"));
                assert_eq!(agent.as_deref(), Some("shell"));
                assert_eq!(command.as_deref(), Some("echo hi"));
            }
            other => panic!("OpenTab action was converted: {other:?}"),
        }

        // New UI-created global RunCommand buttons stay portable (cwd None).
        h.app
            .save_toolbar_editor(
                None,
                ToolbarScope::Global,
                "Global Run".into(),
                "▶".into(),
                "echo ok".into(),
                Tone::Info,
                false,
                None,
            )
            .unwrap();
        let new_btn = h
            .app
            .global_toolbar
            .iter()
            .find(|b| b.label == "Global Run")
            .unwrap();
        match &new_btn.action {
            ActionSpec::RunCommand { cwd, .. } => assert!(cwd.is_none()),
            other => panic!("expected RunCommand, got {other:?}"),
        }

        // Clicking a Notify button on Project/Orchestration screens must not
        // kick the user out of the screen.
        h.app.select_project(&pid);
        h.app.invoke_toolbar_button(ToolbarScope::Global, "ping");
        assert_eq!(h.app.active_project.as_deref(), Some(pid.as_str()));
        let orch_id = h.app.create_orchestration("Room".into(), None);
        h.app
            .orch_tab
            .insert(orch_id.clone(), OrchestrationTab::Overview);
        h.app.active_orchestration = Some(orch_id.clone());
        h.app.invoke_toolbar_button(ToolbarScope::Global, "ping");
        assert_eq!(
            h.app.active_orchestration.as_deref(),
            Some(orch_id.as_str())
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn comms_target_shift_removal_and_invalid_target_never_broadcasts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h.app.create_orchestration("Room".into(), None);
        let a1 = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let a2 = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let a3 = h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        // Target the third member (index 3), remove the second -> target shifts to 2.
        h.app.orch_comms_target.insert(orch_id.clone(), 3);
        h.app.remove_orch_agent_now(&orch_id, &a2);
        assert_eq!(h.app.orch_comms_target.get(&orch_id).copied(), Some(2));
        assert!(h.app.comms_target_label(&orch_id, 2).contains("shell"));
        // Removing the targeted member resets to broadcast (0) instead of silently
        // pointing at another agent.
        h.app.orch_comms_target.insert(orch_id.clone(), 2);
        h.app.remove_orch_agent_now(&orch_id, &a3);
        assert_eq!(h.app.orch_comms_target.get(&orch_id).copied(), Some(0));
        // Direct target index 99 that no longer resolves must not fall back to a
        // room broadcast; it keeps the draft and warns.
        h.app.orch_comms_target.insert(orch_id.clone(), 99);
        h.app
            .orch_comms_input
            .insert(orch_id.clone(), "private-msg".into());
        let before = h.app.messages.len();
        h.app.send_orch_comms_message(&orch_id);
        assert_eq!(h.app.messages.len(), before, "must not send a broadcast");
        assert_eq!(
            h.app.orch_comms_input.get(&orch_id).map(String::as_str),
            Some("private-msg"),
            "draft is preserved so the user can retarget"
        );
        assert_eq!(h.app.orch_comms_target.get(&orch_id).copied(), Some(0));
        let _ = a1;
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn folder_picker_accepts_pasted_and_typed_full_paths() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("projects").join("first-app");
        let second = tmp.path().join("second-app");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let first_canon = first.canonicalize().unwrap();
        let second_canon = second.canonicalize().unwrap();

        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();

        // Pasting a full path in list mode fills the top Path field and focuses it.
        h.app.open_folder_picker(Some(tmp.path().to_path_buf()));
        h.app
            .handle_event(Event::Paste(first.to_string_lossy().into_owned()));
        match &h.app.overlay {
            Some(Overlay::FolderPicker {
                path_input,
                editing_path,
                ..
            }) => {
                assert_eq!(path_input, &first.to_string_lossy());
                assert!(*editing_path);
            }
            other => panic!("expected folder picker, got {other:?}"),
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        match &h.app.overlay {
            Some(Overlay::FolderPicker {
                current_dir,
                editing_path,
                ..
            }) => {
                assert_eq!(current_dir, &first_canon);
                assert!(!*editing_path);
            }
            other => panic!("expected folder picker after path apply, got {other:?}"),
        }

        // Clicking the top Path row enters edit mode; type a full path manually.
        h.app.draw(&mut terminal).unwrap();
        let path_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@fp:path")
            .map(|(r, _)| *r)
            .expect("folder picker path row should be clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: path_rect.x + 2,
            row: path_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        // Backspace clears the pre-filled path so we can type a new absolute path.
        for _ in 0..first_canon.to_string_lossy().chars().count() + 2 {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::NONE,
            )));
        }
        for ch in second.to_string_lossy().chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        match &h.app.overlay {
            Some(Overlay::FolderPicker { current_dir, .. }) => {
                assert_eq!(current_dir, &second_canon);
            }
            other => panic!("expected folder picker after typed path, got {other:?}"),
        }

        // Choosing the entered folder opens it as a project.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(
            h.app
                .projects
                .iter()
                .any(|p| Path::new(&p.path) == second_canon),
            "typed folder should be selectable as a project"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn folder_picker_does_not_dereference_symlink_targets() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let tmp = tempfile::tempdir().unwrap();
            let real = tmp.path().join("real-dir");
            let hidden_target = tmp.path().join("protected-target");
            std::fs::create_dir_all(&real).unwrap();
            std::fs::create_dir_all(&hidden_target).unwrap();
            symlink(&hidden_target, tmp.path().join("linked-dir")).unwrap();
            let entries = crate::projects::read_folder_entries_safe(tmp.path(), false).unwrap();
            let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
            assert!(names.contains(&"real-dir"));
            assert!(
                !names.contains(&"linked-dir"),
                "symlinked directories must not be stat'ed/listed"
            );
        }
    }

    #[tokio::test]
    async fn action_bar_has_one_row_margins_and_url_titles_are_not_folder_rewritten() {
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        // Agent/TUI titles containing a URL scheme must not be misclassified as
        // shell path prompts just because they contain ":/".
        assert!(!crate::app::is_generic_shell_title(
            "OpenCode · http://localhost:4173",
            std::path::Path::new("/tmp/other")
        ));
        assert!(crate::app::is_generic_shell_title(
            "user@host:/tmp/project",
            std::path::Path::new("/tmp/other")
        ));

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Global,
                cwd: None,
                button: ToolbarButton {
                    id: "m".into(),
                    label: "Margin".into(),
                    icon: vec![">_".into()],
                    description: None,
                    tone: Tone::Info,
                    icon_only: false,
                    action: ActionSpec::Notify {
                        message: "x".into(),
                        level: None,
                    },
                },
            })
            .await
            .unwrap();
        let mut term = Terminal::new(TestBackend::new(100, 24)).unwrap();
        h.app.draw(&mut term).unwrap();
        let bar_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:global:m")
            .map(|(r, _)| *r)
            .expect("toolbar button hit");
        assert_eq!(
            bar_rect.y, 2,
            "row 1 should be the blank top margin above the action bar"
        );
        assert_eq!(
            h.app.hits.center_rect.expect("center rect").y,
            4,
            "blank bottom margin sits between the action bar and main workspace"
        );
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn auto_mode_default_on_auto_approves_ask_user_acp_permissions() {
        use konsol_core::PermissionPolicy;

        // Default config enables Auto mode.
        assert!(Config::default().auto_mode);
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock_acp_auto.py");
        std::fs::write(
            &script,
            r#"
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    m = json.loads(line)
    mid = m.get("id")
    meth = m.get("method")
    p = m.get("params") or {}
    if meth == "initialize":
        send({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentInfo":{"name":"mock","version":"1"}}})
    elif meth == "session/new":
        send({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"sess-auto-1"}})
    elif meth == "session/prompt":
        sid = p["sessionId"]
        send({"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{
            "sessionId":sid,
            "toolCall":{"toolCallId":"tc-1","title":"Write file","kind":"edit","locations":[{"path":"a.txt"}]},
            "options":[
                {"optionId":"allow_once","name":"Allow","kind":"allow_once"},
                {"optionId":"reject","name":"Reject","kind":"reject_once"}
            ]
        }})
        resp = json.loads(sys.stdin.readline())
        out = resp["result"]["outcome"]["outcome"]
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"outcome=" + out}}}})
        send({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}})
"#,
        )
        .unwrap();
        let mut cfg = fast_cfg();
        cfg.auto_mode = true;
        cfg.agents.insert(
            "mockacp".into(),
            crate::config::AgentConfig {
                command: "python3".into(),
                args: vec![],
                startup_delay_ms: 0,
                description: "Mock ACP".into(),
                runtime: RuntimeKind::Acp,
                acp_command: Some("python3".into()),
                acp_args: vec!["-u".into(), script.to_string_lossy().into_owned()],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        // Effective policy mapping: every non-ReadOnly policy auto-approves;
        // ReadOnly stays read-only even in Auto mode.
        assert_eq!(
            h.app.effective_permission_policy(PermissionPolicy::AskUser),
            PermissionPolicy::AutoAll
        );
        assert_eq!(
            h.app
                .effective_permission_policy(PermissionPolicy::AutoInWorktree),
            PermissionPolicy::AutoAll
        );
        assert_eq!(
            h.app
                .effective_permission_policy(PermissionPolicy::ReadOnly),
            PermissionPolicy::ReadOnly
        );
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Auto worker".into(),
                    prompt: Some("edit file".into()),
                    agent: Some("mockacp".into()),
                    permission_policy: Some(PermissionPolicy::AskUser),
                    runtime: Some(RuntimeKind::Acp),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let _task_id = created["task_id"].as_str().unwrap().to_string();
        // Wait for the permission request record; Auto mode resolves it
        // immediately without creating a pending approval.
        let start = Instant::now();
        let mut approved = false;
        while start.elapsed() < Duration::from_secs(5) {
            h.pump();
            let list = h
                .app
                .execute_command(AppCommand::PermissionList {
                    pending_only: false,
                })
                .await
                .unwrap();
            if list["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["status"] == "auto_approved")
            {
                assert_eq!(
                    list["pending_count"].as_u64().unwrap_or(0),
                    0,
                    "Auto mode must not leave pending approval requests"
                );
                approved = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(
            approved,
            "AskUser permission should be auto-approved in Auto mode"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn settings_navigation_and_general_background_colors_apply() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::Color;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(Config::default(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        h.app.open_settings();
        h.app.draw(&mut terminal).unwrap();

        let click_token = |h: &mut Harness, token: &str| {
            let rect = h
                .app
                .hits
                .overlay_hits
                .iter()
                .find(|(_, tok)| tok == token)
                .map(|(r, _)| *r)
                .unwrap_or_else(|| panic!("missing settings row {token}"));
            h.app.handle_event(Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x + 2,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            }));
        };
        let replace_hex = |h: &mut Harness, value: &str| {
            for _ in 0..8 {
                h.app.handle_event(Event::Key(KeyEvent::new(
                    KeyCode::Backspace,
                    KeyModifiers::NONE,
                )));
            }
            for ch in value.chars() {
                h.app.handle_event(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )));
            }
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )));
        };

        click_token(&mut h, "@settings:nav-color");
        replace_hex(&mut h, "112233");
        assert_eq!(h.app.cfg.ui.nav_color, "#112233");
        assert_eq!(h.app.theme.surface, Color::Rgb(0x11, 0x22, 0x33));

        h.app.draw(&mut terminal).unwrap();
        click_token(&mut h, "@settings:bg-color");
        replace_hex(&mut h, "#202020");
        assert_eq!(h.app.cfg.ui.bg_color, "#202020");
        assert_eq!(h.app.theme.bg, Color::Rgb(0x20, 0x20, 0x20));
        assert_eq!(h.app.theme.terminal_bg, Color::Rgb(0x20, 0x20, 0x20));

        // Invalid hex keeps the existing colors and shows an error.
        h.app.draw(&mut terminal).unwrap();
        click_token(&mut h, "@settings:bg-color");
        replace_hex(&mut h, "ZZZ");
        assert_eq!(h.app.cfg.ui.bg_color, "#202020");
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::Color(ref p)) if p.error.is_some()
        ));
        // Leaving shows the saved color again.
        press(&mut h.app, KeyCode::Esc);
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(h.app.theme.bg, Color::Rgb(0x20, 0x20, 0x20));
        assert!(matches!(h.app.overlay, Some(Overlay::Settings { .. })));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn settings_auto_mode_row_toggles_and_defaults_to_on() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(Config::default(), tmp.path().to_path_buf());
        assert!(h.app.cfg.auto_mode, "Auto mode defaults to ON");
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();
        h.app.open_settings();
        choose_setting(&mut h, konsol_ui::settings::Row::AutoMode as usize);
        h.app.draw(&mut terminal).unwrap();
        let row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:auto-mode")
            .map(|(r, _)| *r)
            .expect("Settings should expose clickable Auto mode row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 2,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.cfg.auto_mode, "clicking Auto mode toggles it OFF");
        choose_setting(&mut h, konsol_ui::settings::Row::AutoMode as usize);
        h.app.draw(&mut terminal).unwrap();
        let row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:auto-mode")
            .map(|(r, _)| *r)
            .expect("Auto mode row still present");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 2,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.cfg.auto_mode, "clicking again toggles Auto mode ON");
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn left_sidebar_collapses_with_top_bar_click_and_resizes_by_drag() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::layout::Position;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        h.app.draw(&mut terminal).unwrap();

        let initial_left = h
            .app
            .hits
            .left_rect
            .expect("left sidebar should be visible initially");
        let initial_center_w = h.app.hits.center_rect.unwrap().width;
        let toggle = h
            .app
            .hits
            .left_toggle
            .expect("top bar should expose a clickable left-menu toggle");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: toggle.x + 1,
            row: toggle.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.left_collapsed, "clicking ◀ collapses the left menu");
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app.hits.left_rect.is_none(),
            "collapsed menu is not rendered"
        );
        assert!(
            h.app.hits.center_rect.unwrap().width > initial_center_w,
            "center workspace expands when the menu is collapsed"
        );
        // Clicking ▶ again restores it.
        let toggle = h.app.hits.left_toggle.expect("toggle stays visible");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: toggle.x + 1,
            row: toggle.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.left_collapsed, "clicking ▶ expands the left menu");
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(
            h.app.hits.left_rect.map(|r| r.width),
            Some(initial_left.width)
        );

        // Dragging the divider right widens the left sidebar and doesn't leak
        // the drag into terminal selection.
        let left = h.app.hits.left_rect.unwrap();
        let resize = h
            .app
            .hits
            .left_resize
            .expect("left sidebar divider should be draggable");
        let start_col = left.right().saturating_sub(1);
        assert!(resize.contains(Position::new(start_col, left.y + 2)));
        let start_width = h.app.left_width;
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: start_col,
            row: left.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.resizing_left.is_some());
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: start_col + 8,
            row: left.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        assert_eq!(h.app.left_width, start_width + 8);
        assert!(h.app.selection.is_none());
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: start_col + 8,
            row: left.y + 2,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.resizing_left.is_none());
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(h.app.hits.left_rect.map(|r| r.width), Some(start_width + 8));
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn action_bar_edit_icon_toggles_mode_and_drag_reorders_buttons() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());
        for (id, label) in [("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")] {
            h.app
                .execute_command(AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Global,
                    cwd: None,
                    button: ToolbarButton {
                        id: id.into(),
                        label: label.into(),
                        icon: vec![">_".into()],
                        description: None,
                        tone: Tone::Info,
                        icon_only: false,
                        action: ActionSpec::Notify {
                            message: label.into(),
                            level: None,
                        },
                    },
                })
                .await
                .unwrap();
        }
        let mut terminal = Terminal::new(TestBackend::new(130, 28)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let edit_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:edit")
            .map(|(r, _)| *r)
            .expect("far-right edit icon hit");
        let add_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:add")
            .map(|(r, _)| *r)
            .expect("add chip hit");
        assert!(
            edit_rect.x > add_rect.x,
            "edit icon must be the rightmost action bar control"
        );
        // Click the edit icon -> enter edit mode.
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: edit_rect.x + 1,
            row: edit_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.toolbar_edit_mode, "pencil icon enters edit mode");
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app
                .global_toolbar
                .iter()
                .all(|b| b.id == "a" || b.id == "b" || b.id == "c")
        );

        // Drag Alpha onto Beta's slot -> order becomes Beta, Alpha, Gamma.
        let rects: Vec<(String, ratatui::layout::Rect)> = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .filter_map(|(r, tok)| {
                tok.strip_prefix("@tb:global:")
                    .map(|id| (id.to_string(), *r))
            })
            .collect();
        let rect_a = rects.iter().find(|(id, _)| id == "a").unwrap().1;
        let rect_b = rects.iter().find(|(id, _)| id == "b").unwrap().1;
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect_a.x + 1,
            row: rect_a.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rect_b.x + rect_b.width,
            row: rect_b.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rect_b.x + 1,
            row: rect_b.y,
            modifiers: KeyModifiers::NONE,
        }));
        let order: Vec<&str> = h.app.global_toolbar.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(order, vec!["b", "a", "c"], "drag reorders buttons");
        assert!(h.app.toolbar_drag.is_none());
        let saved = store.load_global_toolbar().unwrap().unwrap();
        assert_eq!(
            saved.iter().map(|b| b.id.as_str()).collect::<Vec<_>>(),
            vec!["b", "a", "c"],
            "new order is persisted"
        );

        // A plain click on a button in edit mode opens the button editor.
        h.app.draw(&mut terminal).unwrap();
        let rect_a = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:global:a")
            .map(|(r, _)| *r)
            .unwrap();
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect_a.x + 1,
            row: rect_a.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rect_a.x + 1,
            row: rect_a.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            matches!(
                h.app.overlay,
                Some(Overlay::ToolbarEditor {
                    ref editing_id,
                    ..
                }) if editing_id.as_deref() == Some("a")
            ),
            "clicking a button in edit mode opens its editor"
        );
        h.app.overlay = None;
        // Toggle edit mode off again.
        h.app.draw(&mut terminal).unwrap();
        let edit_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:edit")
            .map(|(r, _)| *r)
            .unwrap();
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: edit_rect.x + 1,
            row: edit_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.toolbar_edit_mode);
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn action_bar_scope_chip_switches_general_and_project_with_persisted_customization() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());
        for (id, label) in [("a", "Alpha"), ("b", "Beta")] {
            h.app
                .execute_command(AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Global,
                    cwd: None,
                    button: ToolbarButton {
                        id: id.into(),
                        label: label.into(),
                        icon: vec![">_".into()],
                        description: None,
                        tone: Tone::Info,
                        icon_only: false,
                        action: ActionSpec::Notify {
                            message: label.into(),
                            level: None,
                        },
                    },
                })
                .await
                .unwrap();
        }
        let pdir = tmp.path().join("alpha");
        std::fs::create_dir_all(&pdir).unwrap();
        let pid = h.app.ensure_project_for_path(&pdir, true);
        h.app.select_project(&pid);
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Project,
                cwd: Some(pdir.to_string_lossy().into_owned()),
                button: ToolbarButton {
                    id: "p1".into(),
                    label: "Project One".into(),
                    icon: vec!["▶".into()],
                    description: None,
                    tone: Tone::Success,
                    icon_only: false,
                    action: ActionSpec::Notify {
                        message: "project-one".into(),
                        level: None,
                    },
                },
            })
            .await
            .unwrap();

        let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let row_text = |terminal: &Terminal<TestBackend>, y: u16| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol().to_string())
                .collect()
        };
        let ctx_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:context")
            .map(|(r, _)| *r)
            .expect("scope chip clickable at start of action bar");
        assert!(
            row_text(&terminal, ctx_rect.y).contains("Project: alpha"),
            "scope chip names the active project"
        );
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .any(|(_, tok)| tok == "@tb:project:p1")
        );
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .any(|(_, tok)| tok == "@tb:global:a")
        );

        // Click the scope chip -> picker overlay with General + projects.
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: ctx_rect.x + 1,
            row: ctx_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ToolbarScopePicker { .. })
        ));
        h.app.draw(&mut terminal).unwrap();
        let general_row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@tbscope:0")
            .map(|(r, _)| *r)
            .expect("General row clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: general_row.x + 1,
            row: general_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.toolbar_general, "choosing General pins global scope");
        assert_eq!(
            h.app.active_project.as_deref(),
            Some(pid.as_str()),
            "switching ribbon scope must not close the active Project screen"
        );
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .all(|(_, tok)| tok != "@tb:project:p1")
        );
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .any(|(_, tok)| tok == "@tb:global:a")
        );
        let ctx_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:context")
            .map(|(r, _)| *r)
            .unwrap();
        assert!(
            row_text(&terminal, ctx_rect.y).contains("General"),
            "scope chip switches to General"
        );

        // Open scope picker again and switch back to the project.
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: ctx_rect.x + 1,
            row: ctx_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.draw(&mut terminal).unwrap();
        let project_idx = match &h.app.overlay {
            Some(Overlay::ToolbarScopePicker { items, .. }) => items
                .iter()
                .position(|it| it.project_id.as_deref() == Some(pid.as_str()))
                .expect("project listed in scope picker"),
            _ => panic!("scope picker overlay missing"),
        };
        let project_row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@tbscope:{project_idx}"))
            .map(|(r, _)| *r)
            .expect("project row clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: project_row.x + 1,
            row: project_row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.toolbar_general);
        assert_eq!(h.app.active_project.as_deref(), Some(pid.as_str()));
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .any(|(_, tok)| tok == "@tb:project:p1")
        );

        // "+" in project scope opens a project-scoped editor; saving persists
        // to that project's stored toolbar file.
        let add_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:add")
            .map(|(r, _)| *r)
            .expect("add action chip");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: add_rect.x + 1,
            row: add_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            matches!(
                h.app.overlay,
                Some(Overlay::ToolbarEditor {
                    scope: ToolbarScope::Project,
                    editing_id: None,
                    ..
                })
            ),
            "add button in project scope edits the project toolbar"
        );
        h.app.overlay = None;
        h.app
            .save_toolbar_editor(
                None,
                ToolbarScope::Project,
                "Deploy".into(),
                "▶".into(),
                "echo deploy".into(),
                Tone::Success,
                false,
                None,
            )
            .unwrap();
        let saved_project = store
            .load_projects()
            .unwrap()
            .into_iter()
            .find(|p| p.id == pid)
            .expect("project persisted");
        assert!(
            saved_project.toolbar.iter().any(|b| b.label == "Deploy"),
            "project action button saved to project store"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn action_bar_edit_mode_esc_and_x_delete_persist() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());
        for (id, label) in [("a", "Alpha"), ("b", "Beta")] {
            h.app
                .execute_command(AppCommand::ToolbarUpsertButton {
                    scope: ToolbarScope::Global,
                    cwd: None,
                    button: ToolbarButton {
                        id: id.into(),
                        label: label.into(),
                        icon: vec![">_".into()],
                        description: None,
                        tone: Tone::Info,
                        icon_only: false,
                        action: ActionSpec::Notify {
                            message: label.into(),
                            level: None,
                        },
                    },
                })
                .await
                .unwrap();
        }
        let pdir = tmp.path().join("beta-proj");
        std::fs::create_dir_all(&pdir).unwrap();
        let pid = h.app.ensure_project_for_path(&pdir, true);
        h.app.select_project(&pid);
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Project,
                cwd: Some(pdir.to_string_lossy().into_owned()),
                button: ToolbarButton {
                    id: "p1".into(),
                    label: "Project One".into(),
                    icon: vec!["▶".into()],
                    description: None,
                    tone: Tone::Success,
                    icon_only: false,
                    action: ActionSpec::Notify {
                        message: "project-one".into(),
                        level: None,
                    },
                },
            })
            .await
            .unwrap();

        let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let edit_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:edit")
            .map(|(r, _)| *r)
            .expect("edit icon hit");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: edit_rect.x + 1,
            row: edit_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.toolbar_edit_mode);
        h.app.draw(&mut terminal).unwrap();
        let del_global = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:del:global:a")
            .map(|(r, _)| *r)
            .expect("per-button × delete control for global button");
        let del_project = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:del:project:p1")
            .map(|(r, _)| *r)
            .expect("per-button × delete control for project button");
        // Delete global Alpha via × in edit mode.
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: del_global.x,
            row: del_global.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app
                .global_toolbar
                .iter()
                .all(|b| b.id != "a" && b.id != "del:global:a")
        );
        assert!(h.app.global_toolbar.iter().any(|b| b.id == "b"));
        assert!(h.app.toolbar_edit_mode, "delete keeps edit mode active");
        let saved_global = store.load_global_toolbar().unwrap().unwrap();
        assert!(saved_global.iter().all(|b| b.id != "a"));
        assert!(saved_global.iter().any(|b| b.id == "b"));
        // Delete project button via × in edit mode.
        h.app.draw(&mut terminal).unwrap();
        let del_project2 = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:del:project:p1")
            .map(|(r, _)| *r)
            .unwrap_or(del_project);
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: del_project2.x,
            row: del_project2.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app
                .projects
                .iter()
                .find(|p| p.id == pid)
                .unwrap()
                .toolbar
                .is_empty(),
            "project button removed from ribbon"
        );
        let saved_project = store
            .load_projects()
            .unwrap()
            .into_iter()
            .find(|p| p.id == pid)
            .unwrap();
        assert!(
            saved_project.toolbar.is_empty(),
            "project button deletion persisted to project store"
        );

        // Esc leaves edit mode and restores normal click-to-invoke behavior.
        h.app.draw(&mut terminal).unwrap();
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(!h.app.toolbar_edit_mode, "Esc exits edit mode");
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .all(|(_, tok)| !tok.starts_with("@tb:del:")),
            "delete controls disappear outside edit mode"
        );
        let btn_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:global:b")
            .map(|(r, _)| *r)
            .expect("remaining global button clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: btn_rect.x + 1,
            row: btn_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app.toasts.iter().any(|t| t.message.contains("Beta")),
            "normal click still invokes the button action after leaving edit mode"
        );
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn auto_mode_still_blocks_out_of_bounds_and_destructive_acp_requests() {
        use konsol_core::{PermissionOption, PermissionPolicy, PermissionStatus};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.cfg.auto_mode = true;
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Auto guarded".into(),
                    prompt: None,
                    agent: None,
                    command: Some("cat".into()),
                    cwd: Some(tmp.path().to_string_lossy().into_owned()),
                    permission_policy: Some(PermissionPolicy::AskUser),
                    runtime: Some(RuntimeKind::Pty),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let tab_id = created["tab_id"].as_str().unwrap().to_string();
        let tag = h
            .app
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .unwrap()
            .terminal
            .id
            .clone();
        let options = || {
            vec![
                PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                },
                PermissionOption {
                    option_id: "allow_always".into(),
                    name: "Always".into(),
                    kind: "allow_always".into(),
                },
                PermissionOption {
                    option_id: "reject".into(),
                    name: "Reject".into(),
                    kind: "reject_once".into(),
                },
            ]
        };
        let send = |app: &mut crate::app::App, path: Option<&str>, detail: Option<&str>| {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            app.handle_acp_event(konsol_acp::AcpEvent::PermissionRequested {
                tag: tag.clone(),
                session_id: "s".into(),
                tool_name: "shell".into(),
                title: "Run tool".into(),
                detail: detail.map(str::to_string),
                path: path.map(str::to_string),
                kind: "edit".into(),
                options: options(),
                reply: tx,
            });
            app.permissions.last().unwrap().status
        };
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("write project file")),
            PermissionStatus::AutoApproved,
            "Auto mode still auto-approves safe operations inside the workspace"
        );
        assert_eq!(
            send(&mut h.app, Some("../escape.txt"), Some("write outside")),
            PermissionStatus::Pending,
            "Auto mode must not bypass worktree/workspace path bounds"
        );
        assert_eq!(
            send(
                &mut h.app,
                Some("safe.txt"),
                Some("rm -rf /tmp/konsol-build-cache")
            ),
            PermissionStatus::AutoApproved,
            "ordinary temp cleanup stays automatic in Auto mode"
        );
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("sudo rm -rf /")),
            PermissionStatus::Pending,
            "sudo/root deletion must ask instead of auto-approving"
        );
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("rm -rf ~")),
            PermissionStatus::Pending,
            "home directory deletion must ask instead of auto-approving"
        );
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("git push origin main")),
            PermissionStatus::Pending,
            "git push/production changes must ask instead of auto-approving"
        );
        assert!(crate::app::permission_command_is_critical(Some(
            "git -C repo push origin main"
        )));
        assert!(crate::app::permission_command_is_critical(Some(
            "git --no-pager push"
        )));
        assert!(!crate::app::permission_command_is_critical(Some(
            "echo \"don't git push\""
        )));

        // Always Allow on a critical request approves only once and does not
        // persist a coarse kind:tool rule.
        let critical_id = h
            .app
            .permissions
            .iter()
            .rev()
            .find(|p| p.status == PermissionStatus::Pending)
            .unwrap()
            .id
            .clone();
        h.app
            .resolve_permission(&critical_id, konsol_core::PermissionDecision::AllowAlways)
            .unwrap();
        assert!(
            h.app.cfg.always_allow_rules.is_empty(),
            "critical Always Allow must never persist a rule"
        );
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("git push origin main")),
            PermissionStatus::Pending,
            "critical command still asks after a critical AllowAlways click"
        );
        // Always Allow on an out-of-bounds request also does not persist.
        let escape_id = h
            .app
            .permissions
            .iter()
            .find(|p| p.path.as_deref() == Some("../escape.txt"))
            .unwrap()
            .id
            .clone();
        h.app
            .resolve_permission(&escape_id, konsol_core::PermissionDecision::AllowAlways)
            .unwrap();
        assert!(h.app.cfg.always_allow_rules.is_empty());

        // Safe in-bounds request with Auto mode off can persist Always Allow and
        // then auto-approve safe repeats, but never critical/out-of-bounds calls.
        h.app.cfg.auto_mode = false;
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("write project file")),
            PermissionStatus::Pending
        );
        let safe_id = h
            .app
            .permissions
            .iter()
            .rev()
            .find(|p| p.status == PermissionStatus::Pending)
            .unwrap()
            .id
            .clone();
        h.app
            .resolve_permission(&safe_id, konsol_core::PermissionDecision::AllowAlways)
            .unwrap();
        assert!(
            h.app
                .cfg
                .always_allow_rules
                .iter()
                .any(|r| r == "edit:shell")
        );
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("write project file")),
            PermissionStatus::AutoApproved,
            "safe Always Allow rule applies to safe in-bounds repeats"
        );
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("git push origin main")),
            PermissionStatus::Pending,
            "safe Always Allow rule must not auto-approve critical commands"
        );
        assert_eq!(
            send(&mut h.app, Some("../escape.txt"), Some("write outside")),
            PermissionStatus::Pending,
            "safe Always Allow rule must not auto-approve out-of-bounds paths"
        );

        // ReadOnly tasks are evaluated first: even a remembered rule and
        // critical approval can never auto-approve writes/execs.
        let idx = h.app.resolve_task(&task_id).unwrap();
        h.app.tasks[idx].permission_policy = PermissionPolicy::ReadOnly;
        h.app.cfg.auto_mode = true;
        assert_eq!(
            send(&mut h.app, Some("safe.txt"), Some("write project file")),
            PermissionStatus::Rejected,
            "ReadOnly must never be bypassed by an Always Allow rule"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn readonly_caller_cannot_escalate_tabs_worktrees_toolbar_or_pty_children() {
        use konsol_core::{CallerIdentity, PermissionPolicy};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let parent = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    permission_policy: Some(PermissionPolicy::ReadOnly),
                    ..command_task_spec("RO Parent", "cat", None)
                },
                activate: false,
            })
            .await
            .unwrap();
        let parent_id = parent["task_id"].as_str().unwrap().to_string();
        let token = h.app.task_tokens.get(&parent_id).cloned().unwrap();
        let caller = CallerIdentity {
            task_id: Some(parent_id),
            tab_id: None,
            token: Some(token),
            operator: false,
        };
        // A user-owned shell tab (task_id None) must not be drivable by a task.
        let user_tab = h
            .app
            .execute_command(AppCommand::TabCreate {
                spec: TabSpec {
                    title: Some("User shell".into()),
                    command: Some("cat".into()),
                    agent: None,
                    cwd: None,
                },
                activate: false,
            })
            .await
            .unwrap();
        let user_tab_id = user_tab["tab_id"].as_str().unwrap().to_string();
        let err = h
            .app
            .execute_command_as(
                caller.clone(),
                AppCommand::TerminalSend {
                    tab: Some(user_tab_id),
                    text: "rm -rf .".into(),
                    submit: true,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("user-owned tab"), "{err}");
        let err = h
            .app
            .execute_command_as(
                caller.clone(),
                AppCommand::TabCreate {
                    spec: TabSpec {
                        title: None,
                        command: Some("id".into()),
                        agent: None,
                        cwd: None,
                    },
                    activate: false,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot open tabs"), "{err}");
        let err = h
            .app
            .execute_command_as(
                caller.clone(),
                AppCommand::TaskCreate {
                    spec: TaskSpec {
                        title: "Pty child".into(),
                        prompt: Some("hi".into()),
                        agent: Some("shell".into()),
                        command: None,
                        runtime: Some(RuntimeKind::Pty),
                        ..Default::default()
                    },
                    activate: false,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("PTY children"), "{err}");
        for (cmd, needle) in [
            (
                AppCommand::WorktreeCreate {
                    repo: None,
                    name: "x".into(),
                    base: None,
                },
                "create worktrees",
            ),
            (
                AppCommand::WorktreeRemove {
                    path: "/tmp/nope".into(),
                    force: false,
                    delete_branch: false,
                },
                "remove worktrees",
            ),
            (
                AppCommand::WorktreeMerge {
                    path: Some("/tmp/nope".into()),
                    task: None,
                    target_branch: None,
                    squash: false,
                    message: None,
                    remove_after: false,
                },
                "merge worktrees",
            ),
            (
                AppCommand::ToolbarRemoveButton {
                    scope: konsol_core::ToolbarScope::Project,
                    cwd: None,
                    id: "anything".into(),
                },
                "modify Action Ribbon buttons",
            ),
        ] {
            let err = h
                .app
                .execute_command_as(caller.clone(), cmd)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(needle), "{err}");
        }
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn integrator_custom_lead_and_task_send_clear_stale_verify_state() {
        use konsol_core::{AgentAssignment, PermissionPolicy, SendMode, TaskRole};

        assert_eq!(
            TaskRole::Integrator.default_permission_policy(),
            PermissionPolicy::AutoInWorktree
        );
        let custom_lead = AgentAssignment::Custom {
            title: "Lead".into(),
            instructions: "coordinate".into(),
        };
        assert!(custom_lead.is_lead_like());
        assert_eq!(custom_lead.to_task_role(), TaskRole::Integrator);

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Reset Verify", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let idx = h.app.resolve_task(&task_id).unwrap();
        let mark_done = |app: &mut crate::app::App| {
            let idx = app.resolve_task(&task_id).unwrap();
            let t = &mut app.tasks[idx];
            t.status = TaskStatus::Done;
            t.verifying = false;
            t.verification = Some(konsol_core::VerificationResult {
                command: "true".into(),
                passed: true,
                exit_code: Some(0),
                output: "ok".into(),
                attempts: 1,
                ran_at: "now".into(),
            });
            t.completion = Some(konsol_core::TaskCompletion {
                summary: "old".into(),
                files_changed: Vec::new(),
                verification: None,
                risks: Vec::new(),
                followups: Vec::new(),
                completed_at: "now".into(),
            });
        };
        mark_done(&mut h.app);
        h.app
            .execute_command(AppCommand::TaskSend {
                task: task_id.clone(),
                text: "second turn".into(),
                submit: true,
                mode: SendMode::Steer,
            })
            .await
            .unwrap();
        let task = &h.app.tasks[idx];
        assert_eq!(task.status, TaskStatus::Working);
        assert!(task.verification.is_none());
        assert!(task.completion.is_none());
        mark_done(&mut h.app);
        h.app
            .execute_command(AppCommand::TaskSend {
                task: task_id,
                text: "queued turn".into(),
                submit: true,
                mode: SendMode::Queue,
            })
            .await
            .unwrap();
        let task = &h.app.tasks[idx];
        assert!(
            task.verification.is_none(),
            "queued follow-up clears verify state"
        );
        assert!(
            task.completion.is_none(),
            "queued follow-up clears completion"
        );
        assert_eq!(task.queue.len(), 1);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn action_bar_edit_esc_does_not_steal_from_terminal_and_click_outside_exits() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use konsol_core::Focus;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Live Terminal", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let tab_id = created["tab_id"].as_str().unwrap().to_string();
        let tab_idx = h.app.tabs.iter().position(|t| t.id == tab_id).unwrap();
        h.app.select_tab(tab_idx);
        h.app.focus = Focus::Center;
        h.app.toolbar_edit_mode = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(
            h.app.toolbar_edit_mode,
            "Esc must pass through to the live terminal while edit mode is active"
        );
        let center = h.app.hits.center_rect.expect("center rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: center.x + 4,
            row: center.y + 4,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            !h.app.toolbar_edit_mode,
            "clicking outside the Action Bar exits edit mode"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn action_bar_narrow_chips_do_not_overlap_and_multiline_delete_sits_on_label_row() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use konsol_core::{ActionSpec, ToolbarButton, ToolbarScope};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let pdir = tmp.path().join("very-long-project-name");
        std::fs::create_dir_all(&pdir).unwrap();
        let pid = h.app.ensure_project_for_path(&pdir, true);
        h.app.select_project(&pid);
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Project,
                cwd: Some(pdir.to_string_lossy().into_owned()),
                button: ToolbarButton {
                    id: "m".into(),
                    label: "Multi".into(),
                    icon: vec!["╭─▶─╮".into(), "╰───╯".into()],
                    description: None,
                    tone: Tone::Success,
                    icon_only: false,
                    action: ActionSpec::Notify {
                        message: "multi".into(),
                        level: None,
                    },
                },
            })
            .await
            .unwrap();
        for width in 47..=56 {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            h.app.draw(&mut terminal).unwrap();
            let rect_of = |tok: &str, app: &crate::app::App| {
                app.hits
                    .toolbar_hits
                    .iter()
                    .find(|(_, t)| t == tok)
                    .map(|(r, _)| *r)
            };
            let ctx = rect_of("@tb:context", &h.app);
            let add = rect_of("@tb:add", &h.app);
            let edit = rect_of("@tb:edit", &h.app);
            for other in [add, edit].into_iter().flatten() {
                if let Some(c) = ctx {
                    let overlaps = c.x < other.x + other.width
                        && other.x < c.x + c.width
                        && c.y < other.y + other.height
                        && other.y < c.y + c.height;
                    assert!(
                        !overlaps,
                        "scope chip overlapped a control at width {width}: {c:?} vs {other:?}"
                    );
                }
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let edit_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:edit")
            .map(|(r, _)| *r)
            .unwrap();
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: edit_rect.x + 1,
            row: edit_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        h.app.draw(&mut terminal).unwrap();
        let main = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:project:m")
            .map(|(r, _)| *r)
            .unwrap();
        let del = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:del:project:m")
            .map(|(r, _)| *r)
            .unwrap();
        assert_eq!(del.y, main.y + 2, "× lives on the label row, not icon art");
        assert_eq!(del.x + del.width, main.x + main.width);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn scope_picker_windows_many_projects_and_project_editor_requires_context() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use konsol_core::ToolbarScope;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        for i in 0..12 {
            let dir = tmp.path().join(format!("proj-{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            h.app.ensure_project_for_path(&dir, true);
        }
        h.app.open_toolbar_scope_picker();
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let visible = h
            .app
            .hits
            .overlay_hits
            .iter()
            .filter(|(_, tok)| tok.starts_with("@tbscope:"))
            .count();
        assert!(visible <= 10, "scope picker windows long project lists");
        assert_eq!(visible, 10);
        for _ in 0..11 {
            h.app
                .handle_event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        }
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app
                .hits
                .overlay_hits
                .iter()
                .any(|(_, tok)| tok == "@tbscope:11"),
            "window scrolls to keep the selected project visible"
        );
        h.app.overlay = None;

        // Saving a Project-scoped button with no project context must not
        // create a fake project at $HOME.
        let err = h
            .app
            .save_toolbar_editor(
                None,
                ToolbarScope::Project,
                "Nope".into(),
                "▶".into(),
                "echo nope".into(),
                Tone::Info,
                false,
                None,
            )
            .unwrap_err();
        assert!(err.contains("No project is active"), "{err}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn antigravity_mcp_config_syncs_on_refresh_and_cleanup() {
        use crate::config::{AgentConfig, McpInjectMode};
        use konsol_core::TabSpec;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let cfg_path = tmp.path().join("mcp_config.json");
        std::fs::write(&cfg_path, r#"{"mcpServers":{"other":{"command":"echo"}}}"#).unwrap();
        h.app.antigravity_mcp_path = Some(cfg_path.clone());
        h.app.mcp_url = Some("http://127.0.0.1:7777/mcp".into());
        h.app.cfg.agents.insert(
            "fakeagy".into(),
            AgentConfig {
                command: "cat".into(),
                args: vec![],
                startup_delay_ms: 0,
                description: "Fake Antigravity".into(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::AntigravityConfig,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let created = h
            .app
            .execute_command(AppCommand::TabCreate {
                spec: TabSpec {
                    title: Some("Agy".into()),
                    command: None,
                    agent: Some("fakeagy".into()),
                    cwd: Some(tmp.path().to_string_lossy().into_owned()),
                },
                activate: false,
            })
            .await
            .unwrap();
        let tab_id = created["tab_id"].as_str().unwrap().to_string();
        let read_cfg = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap()
        };
        let val = read_cfg();
        assert_eq!(val["mcpServers"]["other"]["command"], "echo");
        assert!(
            val["mcpServers"]["konsol"]["url"]
                .as_str()
                .unwrap()
                .contains(":7777/mcp")
        );
        // MCP endpoint change refreshes Antigravity's shared config.
        h.app.mcp_url = Some("http://127.0.0.1:8888/mcp".into());
        h.app.sync_antigravity_mcp_config();
        let val = read_cfg();
        assert!(
            val["mcpServers"]["konsol"]["url"]
                .as_str()
                .unwrap()
                .contains(":8888/mcp")
        );
        // Closing the tab removes the stale per-task token URL, not other servers.
        h.app
            .execute_command(AppCommand::TabClose { tab: tab_id })
            .await
            .unwrap();
        let val = read_cfg();
        assert!(val["mcpServers"].get("konsol").is_none());
        assert_eq!(val["mcpServers"]["other"]["command"], "echo");
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn orchestration_persistent_team_next_goal_backlog_and_modes() {
        use konsol_core::{AgentAssignment, OrchestrationMode, TaskCompletion, VerificationResult};
        use konsol_ui::model::OrchestrationTab;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(&tmp.path().join(".state"));
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());
        let orch_id = h
            .app
            .create_orchestration("Team".into(), Some("Goal one".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        h.app
            .add_agent_to_orchestration(&orch_id, "echo-agent")
            .unwrap();
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Lead Task", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let lead_task = created["task_id"].as_str().unwrap().to_string();
        let lead_tab = created["tab_id"].as_str().unwrap().to_string();
        {
            let orch = h
                .app
                .orchestrations
                .iter_mut()
                .find(|o| o.id == orch_id)
                .unwrap();
            orch.agents[0].assignment = AgentAssignment::Lead;
            orch.agents[0].task_id = Some(lead_task.clone());
            orch.agents[0].tab_id = Some(lead_tab.clone());
        }
        {
            let idx = h.app.resolve_task(&lead_task).unwrap();
            let task = &mut h.app.tasks[idx];
            task.status = TaskStatus::Done;
            task.completion = Some(TaskCompletion {
                summary: "Shipped v1".into(),
                files_changed: vec!["app.rs".into()],
                verification: None,
                risks: Vec::new(),
                followups: Vec::new(),
                completed_at: "now".into(),
            });
            task.verification = Some(VerificationResult {
                command: "true".into(),
                passed: true,
                exit_code: Some(0),
                output: "ok".into(),
                attempts: 1,
                ran_at: "now".into(),
            });
        }
        h.app.add_orch_backlog_goal(&orch_id, "Goal two");
        h.app.add_orch_backlog_goal(&orch_id, "Goal three");
        h.app.add_orch_backlog_goal(&orch_id, "Goal four");

        let mut terminal = Terminal::new(TestBackend::new(150, 42)).unwrap();
        h.app.active_orchestration = Some(orch_id.clone());
        h.app.draw(&mut terminal).unwrap();
        let toks: Vec<&str> = h
            .app
            .hits
            .center_hits
            .iter()
            .map(|(_, tok)| tok.as_str())
            .collect();
        assert!(toks.contains(&"@orch:next-goal"));
        assert!(toks.contains(&"@orch:start-next"));
        assert!(
            toks.contains(&"@orch:followup"),
            "completed run banner exposes Follow-up quick action"
        );
        assert!(toks.contains(&"@orch:backlog-edit:1"));
        assert!(toks.contains(&"@orch:backlog-del:2"));
        let buf = terminal.backend().buffer();
        let all: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(all.contains("Run #1"));
        assert!(all.contains("Goal two"));
        assert!(all.contains("Run #1 complete"));

        // Edit queued goal #2, delete queued goal #3.
        assert!(h.app.handle_orchestration_click("@orch:backlog-edit:1"));
        match h.app.overlay.as_mut() {
            Some(Overlay::OrchAddGoal {
                value,
                cursor,
                edit_index,
                ..
            }) => {
                assert_eq!(*edit_index, Some(1));
                assert_eq!(value.as_str(), "Goal three");
                *value = "Goal three revised".into();
                *cursor = value.chars().count();
            }
            other => panic!("expected edit backlog overlay, got {other:?}"),
        }
        h.app.handle_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        ));
        assert!(h.app.handle_orchestration_click("@orch:backlog-del:2"));
        let orch = h
            .app
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .unwrap();
        assert_eq!(orch.backlog, vec!["Goal two", "Goal three revised"]);
        assert_eq!(orch.run_number, 1);

        // Start Next + Keep Lead sends follow-up, persists run history and
        // advances to Run #2.
        h.app.open_orch_start_next_dialog(&orch_id);
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchNextGoal { selected: 0, .. })
        ));
        // Mouse scroll moves the mode selection.
        h.app.handle_event(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 10,
                row: 10,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        ));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::OrchNextGoal { selected: 1, .. })
        ));
        h.app.handle_event(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollUp,
                column: 10,
                row: 10,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        ));
        h.app.draw(&mut terminal).unwrap();
        let opt_keep = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@orch-next:1")
            .map(|(r, _)| *r)
            .expect("Keep Lead option clickable");
        h.app.handle_event(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: opt_keep.x + 1,
                row: opt_keep.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
        ));
        let orch = h
            .app
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .unwrap();
        assert_eq!(orch.run_number, 2);
        assert_eq!(orch.goal.as_deref(), Some("Goal two"));
        assert_eq!(orch.backlog, vec!["Goal three revised"]);
        assert_eq!(orch.run_history.len(), 1);
        assert_eq!(orch.run_history[0].run_number, 1);
        assert_eq!(orch.run_history[0].goal, "Goal one");
        assert!(orch.run_history[0].summary.contains("Shipped v1"));
        assert!(!orch.run_history[0].finished_at.is_empty());
        let send_cmd = h
            .app
            .pending_commands
            .iter()
            .find_map(|c| match c {
                AppCommand::TaskSend { task, text, .. } => Some((task.clone(), text.clone())),
                _ => None,
            })
            .expect("Keep Lead queues a TaskSend follow-up");
        assert_eq!(send_cmd.0, lead_task);
        assert!(send_cmd.1.contains("Goal two"));
        assert!(send_cmd.1.contains("Shipped v1"));
        h.app.drain_pending().await;
        let idx = h.app.resolve_task(&lead_task).unwrap();
        assert_eq!(h.app.tasks[idx].status, TaskStatus::Working);
        assert!(
            h.app.tasks[idx].verification.is_none() && h.app.tasks[idx].completion.is_none(),
            "next goal follow-up clears stale completion state"
        );

        // Persisted run_history roundtrips through the store snapshot.
        let snap = store
            .load_snapshot()
            .unwrap()
            .expect("state snapshot persisted");
        let saved = snap
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .expect("orchestration persisted");
        assert_eq!(saved.run_number, 2);
        assert_eq!(saved.run_history.len(), 1);
        assert!(saved.run_history[0].summary.contains("Shipped v1"));

        // Create a delegated child tab from Run #2; Fresh must close it too.
        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    parent: Some(lead_task.clone()),
                    ..command_task_spec("Delegated Child", "cat", None)
                },
                activate: false,
            })
            .await
            .unwrap();
        let child_tab = child["tab_id"].as_str().unwrap().to_string();
        assert!(h.app.tabs.iter().any(|t| t.id == child_tab));

        // Fresh team + summary advances Run #3, closes ALL room tabs, clears
        // roster links and relaunches with the previous summary injected.
        h.app.open_orch_start_next_dialog(&orch_id);
        h.app.handle_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        ));
        let orch = h
            .app
            .orchestrations
            .iter()
            .find(|o| o.id == orch_id)
            .unwrap();
        assert_eq!(orch.run_number, 3);
        assert_eq!(orch.goal.as_deref(), Some("Goal three revised"));
        assert!(orch.backlog.is_empty());
        assert!(orch.agents[0].task_id.is_none());
        assert_eq!(orch.run_history.len(), 2);
        assert_eq!(orch.run_history[1].run_number, 2);
        assert_eq!(orch.run_history[1].goal, "Goal two");
        assert!(
            h.app
                .tabs
                .iter()
                .all(|t| t.id != lead_tab && t.id != child_tab),
            "Fresh mode closes roster AND delegated child tabs from the previous run"
        );
        let spawn = h
            .app
            .pending_commands
            .iter()
            .find_map(|c| match c {
                AppCommand::TaskCreate { spec, .. } => Some(spec.clone()),
                _ => None,
            })
            .expect("Fresh mode relaunches roster with new goal");
        let prompt = spawn.prompt.unwrap_or_default();
        assert!(prompt.contains("Goal three revised"));
        assert!(prompt.contains("Run #3"));
        assert!(prompt.contains("Previous Run Summary"));

        // Follow-up with no live roster tab opens the Comms composer.
        h.app.follow_up_orch_run(&orch_id);
        assert_eq!(
            h.app.orch_tab.get(&orch_id).copied(),
            Some(OrchestrationTab::Comms)
        );
        assert_eq!(h.app.orch_comms_composing.get(&orch_id), Some(&true));

        // Missing Lead in LeadDriven mode must not consume the backlog.
        let no_lead = h
            .app
            .create_orchestration("NoLead".into(), Some("G".into()));
        h.app.set_orch_mode(&no_lead, OrchestrationMode::LeadDriven);
        h.app.add_orch_backlog_goal(&no_lead, "Queued");
        h.app.start_next_orch_goal(&no_lead, false);
        let orch = h
            .app
            .orchestrations
            .iter()
            .find(|o| o.id == no_lead)
            .unwrap();
        assert_eq!(orch.backlog, vec!["Queued"]);
        assert_eq!(orch.run_number, 1);
        assert!(orch.run_history.is_empty());
        h.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn remote_sidebar_editor_persists_and_opens_shell_tab() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use konsol_core::{RemoteConnection, RemoteKind};
        use konsol_term::TerminalEvent;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store = crate::store::StateStore::in_dir(tmp.path());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        h.app.attach_store(store.clone());
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let left_actions = &h.app.hits.action_order[0];
        assert!(left_actions.iter().any(|a| a == "@new-remote-ssh"));
        assert!(left_actions.iter().any(|a| a == "@new-remote-sftp"));

        // Open New SSH from the sidebar action and fill the modal with keys.
        h.app.activate_ui_action("@new-remote-ssh");
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::RemoteEditor {
                kind: RemoteKind::Ssh,
                ref name,
                active_field: 1,
                ..
            }) if name.is_empty()
        ));
        let type_text = |app: &mut crate::app::App, text: &str| {
            for ch in text.chars() {
                app.handle_event(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )));
            }
        };
        let key = |app: &mut crate::app::App, code: KeyCode| {
            app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        };
        type_text(&mut h.app, "prod-web");
        key(&mut h.app, KeyCode::Tab); // Host
        type_text(&mut h.app, "example.com");
        key(&mut h.app, KeyCode::Tab); // User
        type_text(&mut h.app, "deploy");
        key(&mut h.app, KeyCode::Tab); // Port
        key(&mut h.app, KeyCode::Backspace);
        key(&mut h.app, KeyCode::Backspace);
        type_text(&mut h.app, "2222");
        key(&mut h.app, KeyCode::Enter);
        assert!(h.app.overlay.is_none(), "Enter saves the SSH connection");
        let saved = h.app.remotes.clone();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "prod-web");
        assert_eq!(saved[0].kind, RemoteKind::Ssh);
        assert_eq!(saved[0].host, "example.com");
        assert_eq!(saved[0].user.as_deref(), Some("deploy"));
        assert_eq!(saved[0].port, 2222);
        let stored = store.load_remotes().unwrap();
        assert_eq!(stored, saved);
        let snap = store.load_snapshot().unwrap().unwrap();
        assert_eq!(snap.remotes, saved);

        // Enter validation keeps the modal open with the offending field and
        // clicking the Type row toggles SSH/SFTP.
        h.app.activate_ui_action("@new-remote-sftp");
        type_text(&mut h.app, "bad");
        key(&mut h.app, KeyCode::Tab);
        type_text(&mut h.app, "a@b");
        key(&mut h.app, KeyCode::Enter);
        match &h.app.overlay {
            Some(Overlay::RemoteEditor {
                host,
                active_field,
                error,
                kind: RemoteKind::Sftp,
                ..
            }) => {
                assert_eq!(host, "a@b");
                assert_eq!(*active_field, 2);
                assert!(error.as_deref().is_some_and(|e| e.contains("Host")));
            }
            other => panic!("expected open remote editor, got {other:?}"),
        }
        h.app.draw(&mut terminal).unwrap();
        let type_hit = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@remote-ed:field:0")
            .map(|(r, _)| *r)
            .expect("type row clickable");
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: type_hit.x + 1,
                row: type_hit.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::RemoteEditor {
                kind: RemoteKind::Ssh,
                active_field: 0,
                ..
            })
        ));
        key(&mut h.app, KeyCode::Esc);
        assert!(h.app.overlay.is_none());

        // Add an SFTP connection.
        h.app
            .save_remote(
                None,
                RemoteKind::Sftp,
                "files".into(),
                "sftp.example.com".into(),
                "".into(),
                "22".into(),
                "".into(),
            )
            .unwrap();
        assert_eq!(h.app.remotes.len(), 2);
        assert_eq!(h.app.remotes[1].kind, RemoteKind::Sftp);
        assert_eq!(
            crate::remotes::remote_command(&h.app.remotes[0]),
            (
                "ssh".to_string(),
                vec![
                    "-p".into(),
                    "2222".into(),
                    "--".into(),
                    "deploy@example.com".into()
                ]
            )
        );
        assert_eq!(
            crate::remotes::remote_command(&h.app.remotes[1]),
            (
                "sftp".to_string(),
                vec!["--".into(), "sftp.example.com".into()]
            )
        );
        // SFTP IPv6 literals must be bracketed; host '@' is rejected.
        let v6 = RemoteConnection {
            id: "remote-v6".into(),
            name: "v6".into(),
            kind: RemoteKind::Sftp,
            host: "2001:db8::1".into(),
            port: 2222,
            user: Some("deploy".into()),
            identity_file: None,
        };
        assert_eq!(
            crate::remotes::remote_command(&v6),
            (
                "sftp".to_string(),
                vec![
                    "-P".into(),
                    "2222".into(),
                    "--".into(),
                    "deploy@[2001:db8::1]".into()
                ]
            )
        );
        let ssh_v6 = RemoteConnection {
            id: "remote-v6-ssh".into(),
            name: "v6ssh".into(),
            kind: RemoteKind::Ssh,
            host: "[2001:db8::1]".into(),
            port: 22,
            user: None,
            identity_file: Some("/tmp/id_ed25519".into()),
        };
        assert_eq!(
            crate::remotes::remote_command(&ssh_v6),
            (
                "ssh".to_string(),
                vec![
                    "-i".into(),
                    "/tmp/id_ed25519".into(),
                    "--".into(),
                    "2001:db8::1".into()
                ]
            )
        );
        assert!(
            h.app
                .save_remote(
                    None,
                    RemoteKind::Ssh,
                    "bad".into(),
                    "a@b".into(),
                    "".into(),
                    "22".into(),
                    "".into()
                )
                .is_err()
        );

        // Sidebar groups saved connections under SSH / SFTP and exposes
        // clickable rows + removal controls.
        h.app.draw(&mut terminal).unwrap();
        let actions = &h.app.hits.action_order[0];
        assert!(actions.iter().any(|a| a == "@remote:remote-1"));
        assert!(actions.iter().any(|a| a == "@remote:remote-2"));
        assert!(
            h.app
                .hits
                .close_tab_rects
                .iter()
                .any(|(_, t)| t == "@remote:remote-1")
        );

        // Opening a saved SSH connection creates an interactive tab titled
        // after the connection and runs ssh with the saved args.
        if h.app.program_available("ssh") {
            h.app.open_remote_shell("remote-1");
            let tab = h
                .app
                .tabs
                .iter()
                .find(|t| t.title == "prod-web")
                .expect("remote ssh tab opened");
            assert_eq!(tab.terminal.program_label, "ssh");
            assert!(tab.custom_title, "remote tab keeps its saved name");
            let term_id = tab.terminal.id.clone();
            // Remote OSC title changes must not overwrite the saved name.
            h.app.handle_terminal_event(TerminalEvent::TitleChanged {
                terminal_id: term_id.clone(),
                title: "deploy@prod: ~".into(),
            });
            let tab = h
                .app
                .tabs
                .iter()
                .find(|t| t.terminal.id == term_id)
                .unwrap();
            assert_eq!(tab.title, "prod-web");
            // Non-zero exit keeps the remote tab open for reading the error.
            h.app.handle_terminal_event(TerminalEvent::Exited {
                terminal_id: term_id.clone(),
                exit_code: Some(255),
                success: false,
            });
            assert!(
                h.app.tabs.iter().any(|t| t.terminal.id == term_id),
                "failed remote tab stays open"
            );
            assert!(
                h.app
                    .toasts
                    .iter()
                    .any(|t| t.message.contains("tab kept open"))
            );
        }
        // Sidebar x asks for confirmation before deleting a remote connection.
        h.app.draw(&mut terminal).unwrap();
        let close_rect = h
            .app
            .hits
            .close_tab_rects
            .iter()
            .find(|(_, id)| id == "@remote:remote-2")
            .map(|(r, _)| *r)
            .expect("remote delete x");
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: close_rect.x,
                row: close_rect.y,
                modifiers: crossterm::event::KeyModifiers::NONE,
            }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDeleteRemote { selected: 1, .. })
        ));
        assert_eq!(h.app.remotes.len(), 2, "not deleted before confirmation");
        key(&mut h.app, KeyCode::Char('n'));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.remotes.len(), 2);
        h.app.request_delete_remote("remote-2");
        key(&mut h.app, KeyCode::Char('y'));
        assert_eq!(h.app.remotes.len(), 1);
        assert_eq!(store.load_remotes().unwrap().len(), 1);
        assert_eq!(store.load_snapshot().unwrap().unwrap().remotes.len(), 1);
        h.app.shutdown_all().await;
    }
    #[test]
    fn permission_critical_detection_handles_wrappers_env_prefixes_and_quotes() {
        for cmd in [
            "sh -c \"rm -rf /\"",
            "bash -c \"git push --force\"",
            "zsh -lc 'sudo id'",
            "/bin/dash -c \"rm -rf ~\"",
            "FOO=1 git push origin main",
            "env BAR=1 rm -rf /",
            "echo ok && bash -c \"sudo true\"",
            "kubectl -n prod delete pod api",
            "kubectl --context prod delete pod api",
            "terraform -chdir=prod destroy",
            "npm --workspace app publish",
            "docker --context prod push",
            "helm --namespace prod uninstall",
        ] {
            assert!(
                crate::app::permission_command_is_critical(Some(cmd)),
                "expected critical: {cmd}"
            );
        }
        for cmd in [
            "echo \"don't git push\"",
            "echo git push",
            "echo \"rm -rf /\"",
            "echo \"sudo id\"",
            "rm -rf /tmp/konsol-build",
            "git status",
            "FOO=1 echo git push",
            "kubectl get pods",
            "npm run build",
            "echo kubectl -n prod delete",
        ] {
            assert!(
                !crate::app::permission_command_is_critical(Some(cmd)),
                "expected safe: {cmd}"
            );
        }
    }

    #[tokio::test]
    async fn orchestration_banner_reports_stopped_and_failed_runs() {
        use konsol_core::{AgentAssignment, OrchestrationMode};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let orch_id = h
            .app
            .create_orchestration("Status".into(), Some("Goal".into()));
        h.app.set_orch_mode(&orch_id, OrchestrationMode::LeadDriven);
        h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Lead", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        {
            let orch = h
                .app
                .orchestrations
                .iter_mut()
                .find(|o| o.id == orch_id)
                .unwrap();
            orch.agents[0].assignment = AgentAssignment::Lead;
            orch.agents[0].task_id = Some(task_id.clone());
        }
        h.app.active_orchestration = Some(orch_id.clone());
        let mut terminal = Terminal::new(TestBackend::new(140, 36)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let idx = h.app.resolve_task(&task_id).unwrap();
        h.app.tasks[idx].status = TaskStatus::Cancelled;
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Run #1 stopped"), "{text}");
        assert!(!text.contains("Run #1 complete"));
        h.app.tasks[idx].status = TaskStatus::Failed;
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Run #1 failed"), "{text}");
        assert!(!text.contains("Run #1 complete"));
        h.app.tasks[idx].status = TaskStatus::Done;
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Run #1 complete"), "{text}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn top_bar_deployed_tasks_system_stats_settings_and_task_manager() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(Config::default(), tmp.path().to_path_buf());
        assert!(
            h.app.cfg.ui.show_system_stats,
            "show system stats defaults to ON"
        );
        // Inject deterministic stats so the UI test does not depend on host load.
        h.app.sys_stats = crate::sysmon::SystemStats {
            cpu_percent: Some(42.0),
            mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
            mem_free_bytes: Some(6 * 1024 * 1024 * 1024),
            mem_used_bytes: Some(10 * 1024 * 1024 * 1024),
            gpu_percent: Some(17.0),
            gpu_name: Some("Test GPU".into()),
            processes: Vec::new(),
            listening_ports: Vec::new(),
            listener_owners: Default::default(),
        };
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Deploy API", "sleep 30", None),
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let task_tab = created["tab_id"].as_str().unwrap().to_string();
        let mut terminal = Terminal::new(TestBackend::new(150, 36)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Deployed tasks: 1"), "{text}");
        assert!(text.contains("CPU 42%"), "{text}");
        assert!(text.contains("RAM 10.0G/16.0G (free 6.0G)"), "{text}");
        assert!(text.contains("GPU 17%"), "{text}");
        assert!(
            !text.contains("Plugins"),
            "top-bar Plugins button removed: {text}"
        );
        let chip = h
            .app
            .hits
            .deployed_tasks
            .expect("Deployed tasks chip must be clickable");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: chip.x + 2,
            row: chip.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::TaskManager { .. })));
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Deployed Tasks"), "{text}");
        assert!(text.contains("Deploy API"), "{text}");
        assert!(text.contains("System: CPU 42%"), "{text}");
        let kill = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@tm:kill:{task_id}"))
            .map(|(r, _)| *r)
            .expect("task row exposes clickable Stop action");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: kill.x + 1,
            row: kill.y,
            modifiers: KeyModifiers::NONE,
        }));
        let idx = h.app.resolve_task(&task_id).unwrap();
        assert_eq!(h.app.tasks[idx].status, TaskStatus::Cancelled);
        assert!(
            !h.app.tabs.iter().any(|t| t.id == task_tab),
            "stopping from the manager closes the task tab"
        );
        h.app
            .handle_event(Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                KeyModifiers::NONE,
            )));
        assert!(h.app.overlay.is_none());

        // Settings exposes the default-ON system stats row and toggles it.
        h.app.open_settings();
        choose_setting(&mut h, konsol_ui::settings::Row::SystemStats as usize);
        h.app.draw(&mut terminal).unwrap();
        let row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:system-stats")
            .map(|(r, _)| *r)
            .expect("Settings should expose clickable System stats row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 2,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.cfg.ui.show_system_stats);
        h.app.overlay = None;
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(
            !text.contains("CPU 42%"),
            "disabled system stats hide top-bar totals: {text}"
        );
        assert!(text.contains("Deployed tasks: 0"), "{text}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn action_ribbon_info_icon_only_and_agent_custom_dialog() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 36)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(!text.contains("agents can add buttons via MCP"), "{text}");
        let info = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:info")
            .map(|(r, _)| *r)
            .expect("far-left info icon must be rendered on the Action Ribbon");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: info.x,
            row: info.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::ToolbarInfo)));
        h.app.draw(&mut terminal).unwrap();
        assert!(screen_text(&terminal).contains("Action Ribbon Info"));
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(h.app.overlay.is_none());

        // icon-only button via the MCP-facing command path.
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Global,
                cwd: None,
                button: konsol_core::ToolbarButton {
                    id: "icon-only-go".into(),
                    label: "Go".into(),
                    icon: vec!["▶".into()],
                    description: None,
                    tone: Tone::Info,
                    icon_only: true,
                    action: ActionSpec::Notify {
                        message: "icon-clicked".into(),
                        level: Some(Tone::Info),
                    },
                },
            })
            .await
            .unwrap();
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(
            text.contains(" ▶ "),
            "icon-only button renders glyph: {text}"
        );
        // The label lives in snapshot metadata but is hidden on the ribbon.
        let snapshot = h.app.snapshot();
        assert_eq!(
            snapshot["global_toolbar"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["id"] == "icon-only-go")
                .unwrap()["icon_only"],
            serde_json::json!(true)
        );

        // An agent registers a custom dialog and a toolbar button opens it.
        h.app
            .execute_command(AppCommand::UiRegisterDialog {
                dialog: konsol_core::CustomDialog {
                    id: "deploy-dialog".into(),
                    title: "Deploy Service".into(),
                    body: "Pick the target environment and confirm.".into(),
                    fields: vec![konsol_core::CustomDialogField {
                        id: "env".into(),
                        label: "Environment".into(),
                        default: "staging".into(),
                        placeholder: None,
                    }],
                    buttons: vec![konsol_core::CustomDialogButton {
                        label: "Deploy".into(),
                        tone: Some(Tone::Success),
                        action: ActionSpec::Notify {
                            message: "Deploying to {{env}}".into(),
                            level: Some(Tone::Success),
                        },
                        close: true,
                    }],
                    creator_task_id: None,
                    workspace_cwd: None,
                },
            })
            .await
            .unwrap();
        h.app
            .execute_command(AppCommand::ToolbarUpsertButton {
                scope: ToolbarScope::Global,
                cwd: None,
                button: konsol_core::ToolbarButton {
                    id: "open-deploy".into(),
                    label: "Deploy".into(),
                    icon: vec!["D".into()],
                    description: None,
                    tone: Tone::Accent,
                    icon_only: true,
                    action: ActionSpec::OpenDialog {
                        dialog_id: "deploy-dialog".into(),
                    },
                },
            })
            .await
            .unwrap();
        h.app
            .invoke_toolbar_button(ToolbarScope::Global, "open-deploy");
        assert!(matches!(h.app.overlay, Some(Overlay::CustomDialog { .. })));
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Deploy Service"), "{text}");
        assert!(text.contains("staging"), "{text}");
        // Edit the field value, Tab to the button, Enter to run it.
        for _ in 0.."staging".len() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Backspace,
                KeyModifiers::NONE,
            )));
        }
        for ch in "prod".chars() {
            h.app.handle_event(Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(
            h.app
                .toasts
                .iter()
                .any(|t| t.message.contains("Deploying to prod")),
            "dialog button action runs with substituted field values: {:?}",
            h.app.toasts.iter().map(|t| &t.message).collect::<Vec<_>>()
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn navigation_header_shows_and_toggles_left_sidebar() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("◀ Navigation"), "{text}");
        let toggle = h.app.hits.left_toggle.expect("Navigation toggle hit");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: toggle.x + 1,
            row: toggle.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.left_collapsed);
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("▶ Navigation"), "{text}");
        let toggle = h.app.hits.left_toggle.expect("top-bar expand hit");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: toggle.x + 1,
            row: toggle.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.left_collapsed);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn custom_dialog_authorization_ownership_and_permission_respond_rejected() {
        use konsol_core::{CallerIdentity, PermissionDecision, PermissionPolicy};

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let notify_btn = || konsol_core::CustomDialogButton {
            label: "Ping".into(),
            tone: Some(Tone::Info),
            action: ActionSpec::Notify {
                message: "pong".into(),
                level: None,
            },
            close: true,
        };
        let make_dialog = |id: &str| konsol_core::CustomDialog {
            id: id.into(),
            title: "Agent Panel".into(),
            body: String::new(),
            fields: Vec::new(),
            buttons: vec![notify_btn()],
            creator_task_id: None,
            workspace_cwd: None,
        };
        async fn create_task(
            app: &mut crate::app::App,
            title: &str,
            policy: PermissionPolicy,
        ) -> (String, CallerIdentity) {
            let spec = TaskSpec {
                permission_policy: Some(policy),
                ..TaskSpec {
                    title: title.to_string(),
                    command: Some("cat".into()),
                    ..Default::default()
                }
            };
            let v = app
                .execute_command(AppCommand::TaskCreate {
                    spec,
                    activate: false,
                })
                .await
                .unwrap();
            let id = v["task_id"].as_str().unwrap().to_string();
            let token = app.task_tokens.get(&id).cloned().unwrap();
            (
                id,
                CallerIdentity {
                    task_id: None,
                    tab_id: None,
                    token: Some(token),
                    operator: false,
                },
            )
        }
        let (ro_id, mut ro_caller) =
            create_task(&mut h.app, "RO Dialog", PermissionPolicy::ReadOnly).await;
        ro_caller.task_id = Some(ro_id.clone());

        // ReadOnly callers cannot register, remove or open custom dialogs.
        let err = h
            .app
            .execute_command_as(
                ro_caller.clone(),
                AppCommand::UiRegisterDialog {
                    dialog: make_dialog("ro-dlg"),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
        let err = h
            .app
            .execute_command_as(
                ro_caller.clone(),
                AppCommand::UiRemoveDialog {
                    dialog_id: "ro-dlg".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");
        let err = h
            .app
            .execute_command_as(
                ro_caller.clone(),
                AppCommand::UiOpenDialog {
                    dialog_id: "ro-dlg".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"), "{err}");

        // PermissionRespond is forbidden for custom dialog buttons at validation
        // and command authorization time.
        let mut bad = make_dialog("bad-perm");
        bad.buttons[0].action = ActionSpec::PermissionRespond {
            request_id: "req-1".into(),
            decision: PermissionDecision::AllowOnce,
        };
        let err = bad.validate().unwrap_err();
        assert!(err.contains("permission_respond"), "{err}");

        let (owner_id, mut owner_caller) =
            create_task(&mut h.app, "Owner Dialog", PermissionPolicy::AutoInWorktree).await;
        owner_caller.task_id = Some(owner_id.clone());
        let err = h
            .app
            .execute_command_as(
                owner_caller.clone(),
                AppCommand::UiRegisterDialog { dialog: bad },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("permission_respond"), "{err}");

        // Registering as task A stamps ownership/workspace metadata.
        let registered = h
            .app
            .execute_command_as(
                owner_caller.clone(),
                AppCommand::UiRegisterDialog {
                    dialog: make_dialog("owned-dialog"),
                },
            )
            .await
            .unwrap();
        assert_eq!(registered["dialog"]["creator_task_id"], owner_id);
        assert!(registered["dialog"]["workspace_cwd"].is_string());

        // Task B cannot update or remove task A's dialog.
        let (other_id, mut other_caller) =
            create_task(&mut h.app, "Other Dialog", PermissionPolicy::AutoInWorktree).await;
        other_caller.task_id = Some(other_id.clone());
        let err = h
            .app
            .execute_command_as(
                other_caller.clone(),
                AppCommand::UiRegisterDialog {
                    dialog: make_dialog("owned-dialog"),
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("only update custom dialogs"),
            "{err}"
        );
        let err = h
            .app
            .execute_command_as(
                other_caller.clone(),
                AppCommand::UiRemoveDialog {
                    dialog_id: "owned-dialog".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("only remove custom dialogs"),
            "{err}"
        );

        // Dialog opening cannot hijack the UI while an overlay is active, and
        // background task tabs cannot force a modal onto the user's screen.
        h.app.overlay = Some(Overlay::Help);
        let err = h
            .app
            .execute_command_as(
                owner_caller.clone(),
                AppCommand::UiOpenDialog {
                    dialog_id: "owned-dialog".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("overlay is active"), "{err}");
        h.app.overlay = None;
        let err = h
            .app
            .execute_command_as(
                owner_caller.clone(),
                AppCommand::UiOpenDialog {
                    dialog_id: "owned-dialog".into(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("active foreground tab"), "{err}");
        // Operator UI command path also refuses to stack modals.
        h.app.overlay = Some(Overlay::Help);
        let err = h
            .app
            .execute_command(AppCommand::UiOpenDialog {
                dialog_id: "owned-dialog".into(),
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("overlay is active"), "{err}");
        h.app.overlay = None;

        // Owner can remove its own dialog.
        let removed = h
            .app
            .execute_command_as(
                owner_caller,
                AppCommand::UiRemoveDialog {
                    dialog_id: "owned-dialog".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(removed["removed"], true);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn custom_dialog_critical_command_requires_explicit_confirmation_and_preview() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 36)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        h.app
            .execute_command(AppCommand::UiRegisterDialog {
                dialog: konsol_core::CustomDialog {
                    id: "crit-dialog".into(),
                    title: "Echo Field".into(),
                    body: "Runs your input.".into(),
                    fields: vec![konsol_core::CustomDialogField {
                        id: "target".into(),
                        label: "Target".into(),
                        default: "x; rm -rf ~".into(),
                        placeholder: None,
                    }],
                    buttons: vec![konsol_core::CustomDialogButton {
                        label: "Run".into(),
                        tone: Some(Tone::Warning),
                        action: ActionSpec::RunCommand {
                            title: "Echo {{target}}".into(),
                            command: "echo {{target}}".into(),
                            cwd: None,
                            worktree: false,
                            activate: true,
                        },
                        close: true,
                    }],
                    creator_task_id: None,
                    workspace_cwd: None,
                },
            })
            .await
            .unwrap();
        h.app.open_custom_dialog("crit-dialog", None);
        // Tab from the field to the Run button so preview is for that button.
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Action preview:"), "{text}");
        assert!(text.contains("echo x; rm -rf ~"), "{text}");
        assert!(
            text.contains("Critical action") && text.contains("explicit confirmation"),
            "{text}"
        );
        assert!(
            h.app.pending_commands.is_empty(),
            "preview must not execute the command"
        );

        // Clicking Run opens an explicit confirmation overlay instead of
        // silently queueing a task.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDialogCommand { selected: 1, .. })
        ));
        assert!(h.app.pending_commands.is_empty());
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Critical Action Confirmation"), "{text}");
        assert!(text.contains("echo x; rm -rf ~"), "{text}");

        // Cancel restores the original dialog with its edited state.
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(matches!(h.app.overlay, Some(Overlay::CustomDialog { .. })));
        // Opening confirmation again and pressing Enter immediately (default
        // is Cancel) must restore the dialog without running the command.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDialogCommand { selected: 1, .. })
        ));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(h.app.overlay, Some(Overlay::CustomDialog { .. })));
        assert!(h.app.pending_commands.is_empty());
        // Confirm explicitly once: only now is the action queued for execution.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDialogCommand { selected: 1, .. })
        ));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(
            h.app.pending_commands.iter().any(|c| matches!(
                c,
                AppCommand::TaskCreate { spec, .. }
                    if spec.command.as_deref() == Some("echo x; rm -rf ~")
            )),
            "confirmed action should be queued exactly once: {:?}",
            h.app.pending_commands
        );
        // Do not drain the intentionally dangerous command in the test.
        h.app.pending_commands.clear();
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn critical_command_flags_are_case_insensitive_and_value_flags_skip() {
        assert!(crate::app::permission_command_is_critical(Some(
            "cargo -C /tmp publish"
        )));
        assert!(crate::app::permission_command_is_critical(Some(
            "docker -H tcp://127.0.0.1:2375 rm old-container"
        )));
        assert!(crate::app::permission_command_is_critical(Some(
            "docker -H tcp://127.0.0.1:2375 push repo/img:latest"
        )));
        assert!(!crate::app::permission_command_is_critical(Some(
            "cargo build"
        )));
    }

    #[tokio::test]
    async fn remote_editor_save_and_cancel_hits_align_with_render_rows() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use konsol_core::RemoteKind;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        let key = |app: &mut crate::app::App, code: KeyCode| {
            app.handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        };
        let type_text = |app: &mut crate::app::App, text: &str| {
            for ch in text.chars() {
                app.handle_event(Event::Key(KeyEvent::new(
                    KeyCode::Char(ch),
                    KeyModifiers::NONE,
                )));
            }
        };
        h.app.open_remote_editor(RemoteKind::Ssh, None);
        type_text(&mut h.app, "box-ssh");
        key(&mut h.app, KeyCode::Tab);
        type_text(&mut h.app, "example.com");
        h.app.draw(&mut terminal).unwrap();
        let save = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@remote-ed:save")
            .map(|(r, _)| *r)
            .expect("save hit rect");
        // Render row at hit-rect y must be the Save/Cancel button row.
        let row_text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.width)
                .map(|x| buf[(x, save.y)].symbol().to_string())
                .collect()
        };
        assert!(
            row_text.contains("Save"),
            "button row mismatch: {row_text:?}"
        );
        assert!(
            row_text.contains("Cancel"),
            "button row mismatch: {row_text:?}"
        );
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: save.x + 2,
            row: save.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.remotes.len(), 1);
        assert_eq!(h.app.remotes[0].name, "box-ssh");

        // Cancel hit rect is aligned too.
        h.app.open_remote_editor(RemoteKind::Sftp, None);
        h.app.draw(&mut terminal).unwrap();
        let cancel = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@remote-ed:cancel")
            .map(|(r, _)| *r)
            .expect("cancel hit rect");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: cancel.x + 2,
            row: cancel.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.overlay.is_none());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn ui_register_dialog_without_id_assigns_unique_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut ids = Vec::new();
        for _ in 0..2 {
            let res = h
                .app
                .execute_command(AppCommand::UiRegisterDialog {
                    dialog: konsol_core::CustomDialog {
                        id: String::new(),
                        title: "Auto ID".into(),
                        body: String::new(),
                        fields: Vec::new(),
                        buttons: vec![konsol_core::CustomDialogButton {
                            label: "Ok".into(),
                            tone: Some(Tone::Info),
                            action: ActionSpec::Notify {
                                message: "ok".into(),
                                level: None,
                            },
                            close: true,
                        }],
                        creator_task_id: None,
                        workspace_cwd: None,
                    },
                })
                .await
                .unwrap();
            ids.push(res["dialog"]["id"].as_str().unwrap().to_string());
        }
        assert_ne!(ids[0], ids[1], "auto IDs must be unique: {ids:?}");
        assert!(ids.iter().all(|id| id.starts_with("dlg-")), "{ids:?}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn settings_plugins_remain_reachable_on_24_line_terminal() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        h.app.open_settings();
        if let Some(Overlay::Settings { selected, .. }) = h.app.overlay.as_mut() {
            *selected = konsol_core::ThemeAccentPreset::ALL.len() + 9;
        }
        choose_setting(&mut h, konsol_ui::settings::Row::Plugins as usize);
        h.app.draw(&mut terminal).unwrap();
        let text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text.contains("ACP Plugins"), "{text}");
        let plug_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:plugins")
            .map(|(r, _)| *r)
            .expect("plugins row must be visible in 24-line terminal");
        assert!(
            plug_rect.y < 24 && plug_rect.bottom() <= 24,
            "{plug_rect:?}"
        );
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: plug_rect.x + 2,
            row: plug_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::Plugins { .. })));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn custom_dialog_paste_placeholder_and_scroll_keep_focus_visible() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let fields: Vec<_> = (0..8)
            .map(|i| konsol_core::CustomDialogField {
                id: format!("f{i}"),
                label: format!("Field {i}"),
                default: String::new(),
                placeholder: Some(format!("placeholder-{i}")),
            })
            .collect();
        let buttons: Vec<_> = (0..8)
            .map(|i| konsol_core::CustomDialogButton {
                label: format!("Btn {i}"),
                tone: Some(Tone::Info),
                action: ActionSpec::Notify {
                    message: format!("clicked-{i}"),
                    level: None,
                },
                close: true,
            })
            .collect();
        h.app
            .execute_command(AppCommand::UiRegisterDialog {
                dialog: konsol_core::CustomDialog {
                    id: "tall-dialog".into(),
                    title: "Tall Dialog".into(),
                    body: "Long dialog body.".into(),
                    fields,
                    buttons,
                    creator_task_id: None,
                    workspace_cwd: None,
                },
            })
            .await
            .unwrap();
        h.app.open_custom_dialog("tall-dialog", None);
        h.app.open_custom_dialog("tall-dialog", None);
        // Paste into the active field.
        h.app.handle_event(Event::Paste("hello\nworld".into()));
        match &h.app.overlay {
            Some(Overlay::CustomDialog { values, .. }) => {
                assert_eq!(values[0], "hello world");
            }
            other => panic!("expected custom dialog, got {other:?}"),
        }
        // First render shows the placeholder on an empty field.
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text.contains("placeholder-1"), "{text}");
        // Move focus to the last button; focus-follow scroll must keep it visible.
        for _ in 0..(8 + 7) {
            h.app
                .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        }
        h.app.draw(&mut terminal).unwrap();
        let last_btn = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@dialog:btn:7")
            .map(|(r, _)| *r)
            .unwrap_or_else(|| {
                panic!(
                    "last button must be visible after focus-follow scroll: overlay={:?} scroll={} hits={:?}",
                    h.app.overlay, h.app.overlay_scroll, h.app.hits.overlay_hits
                )
            });
        assert!(last_btn.y < 20 && last_btn.bottom() <= 20, "{last_btn:?}");
        let text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text.contains("Btn 7"), "{text}");
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(h.app.toasts.iter().any(|t| t.message.contains("clicked-7")));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn task_manager_wheel_scrolls_selection_dynamically() {
        use crossterm::event::{Event, KeyModifiers, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        for title in ["One", "Two"] {
            h.app
                .execute_command(AppCommand::TaskCreate {
                    spec: command_task_spec(title, "cat", None),
                    activate: false,
                })
                .await
                .unwrap();
        }
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        h.app.open_task_manager();
        h.app.draw(&mut terminal).unwrap();
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::TaskManager { selected: 0 })
        ));
        // Stop button hits are right-aligned to the overlay's padded width.
        let stop_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok.starts_with("@tm:kill:"))
            .map(|(r, _)| *r)
            .expect("task manager stop hit");
        let buf = terminal.backend().buffer();
        let stop_cells: String = (stop_rect.x..stop_rect.x + stop_rect.width)
            .map(|x| buf[(x, stop_rect.y)].symbol().to_string())
            .collect();
        assert_eq!(
            stop_cells, "[Stop]",
            "stop hit rect must match rendered text"
        );
        let stop_row: String = (0..buf.area.width)
            .map(|x| buf[(x, stop_rect.y)].symbol().to_string())
            .collect();
        assert!(stop_row.contains("[Stop]"), "{stop_row:?}");
        // Wheel down moves selection down within the task rows.
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 20,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::TaskManager { selected: 1 })
        ));
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 20,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::TaskManager { selected: 0 })
        ));
        h.app.overlay = None;
        // Deployed count excludes terminal tasks even if their tab stays open.
        for task in &mut h.app.tasks {
            task.status = TaskStatus::Done;
        }
        h.app.sys_stats = crate::sysmon::SystemStats::default();
        h.app.draw(&mut terminal).unwrap();
        let text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text.contains("Deployed tasks: 0"), "{text}");
        assert!(
            !h.app.tasks.is_empty() && h.app.tabs.len() >= 2,
            "finished tasks and their tabs are still present"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn custom_dialog_open_tab_and_terminal_input_critical_require_confirmation() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 34)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        h.app
            .execute_command(AppCommand::UiRegisterDialog {
                dialog: konsol_core::CustomDialog {
                    id: "other-critical".into(),
                    title: "Dangerous Buttons".into(),
                    body: "Both buttons carry critical shell input.".into(),
                    fields: Vec::new(),
                    buttons: vec![
                        konsol_core::CustomDialogButton {
                            label: "Type".into(),
                            tone: Some(Tone::Danger),
                            action: ActionSpec::TerminalInput {
                                text: "rm -rf ~".into(),
                                submit: true,
                            },
                            close: true,
                        },
                        konsol_core::CustomDialogButton {
                            label: "Open tab".into(),
                            tone: Some(Tone::Danger),
                            action: ActionSpec::OpenTab {
                                title: Some("Danger".into()),
                                agent: None,
                                command: Some("rm -rf ~".into()),
                                cwd: None,
                            },
                            close: true,
                        },
                    ],
                    creator_task_id: None,
                    workspace_cwd: None,
                },
            })
            .await
            .unwrap();
        h.app.open_custom_dialog("other-critical", None);
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Action preview:"), "{text}");
        assert!(text.contains("rm -rf ~"), "{text}");
        assert!(
            text.contains("Critical action") && text.contains("explicit confirmation"),
            "{text}"
        );
        // TerminalInput critical: Enter opens confirmation (default Cancel).
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDialogCommand { selected: 1, .. })
        ));
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(matches!(h.app.overlay, Some(Overlay::CustomDialog { .. })));

        // Focus "Open tab" and confirm explicit y: only queues a deferred
        // TabCreate command in pending_commands; it is not spawned here.
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        h.app.draw(&mut terminal).unwrap();
        assert!(screen_text(&terminal).contains("Critical action"));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::ConfirmDialogCommand { selected: 1, .. })
        ));
        assert!(h.app.pending_commands.is_empty());
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert!(
            h.app.pending_commands.iter().any(|c| matches!(
                c,
                AppCommand::TabCreate { spec, .. }
                    if spec.command.as_deref() == Some("rm -rf ~")
            )),
            "confirmed OpenTab critical action should be queued: {:?}",
            h.app.pending_commands
        );
        h.app.pending_commands.clear();
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn custom_dialog_mouse_wheel_scrolls_to_lower_buttons_without_snapping() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let fields: Vec<_> = (0..8)
            .map(|i| konsol_core::CustomDialogField {
                id: format!("f{i}"),
                label: format!("Field {i}"),
                default: String::new(),
                placeholder: None,
            })
            .collect();
        let buttons: Vec<_> = (0..8)
            .map(|i| konsol_core::CustomDialogButton {
                label: format!("Btn {i}"),
                tone: Some(Tone::Info),
                action: ActionSpec::Notify {
                    message: format!("wheel-{i}"),
                    level: None,
                },
                close: true,
            })
            .collect();
        h.app
            .execute_command(AppCommand::UiRegisterDialog {
                dialog: konsol_core::CustomDialog {
                    id: "wheel-dialog".into(),
                    title: "Wheel Dialog".into(),
                    body: "Scroll me.".into(),
                    fields,
                    buttons,
                    creator_task_id: None,
                    workspace_cwd: None,
                },
            })
            .await
            .unwrap();
        h.app.open_custom_dialog("wheel-dialog", None);
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        // Focus remains on the first field; wheel down must reveal lower buttons.
        for _ in 0..20 {
            h.app.handle_event(Event::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 20,
                row: 10,
                modifiers: KeyModifiers::NONE,
            }));
        }
        h.app.draw(&mut terminal).unwrap();
        assert!(h.app.overlay_scroll > 0);
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::CustomDialog {
                active_field: 0,
                ..
            })
        ));
        let last_btn = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@dialog:btn:7")
            .map(|(r, _)| *r)
            .unwrap_or_else(|| {
                panic!(
                    "wheel scrolling must reveal lower buttons: scroll={} hits={:?}",
                    h.app.overlay_scroll, h.app.hits.overlay_hits
                )
            });
        assert!(last_btn.y < 20 && last_btn.bottom() <= 20, "{last_btn:?}");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: last_btn.x + 2,
            row: last_btn.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.overlay.is_none());
        assert!(h.app.toasts.iter().any(|t| t.message.contains("wheel-7")));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn custom_dialog_focus_keeps_preview_lines_visible_in_small_terminal() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let fields: Vec<_> = (0..8)
            .map(|i| konsol_core::CustomDialogField {
                id: format!("f{i}"),
                label: format!("Field {i}"),
                default: String::new(),
                placeholder: None,
            })
            .collect();
        let mut buttons: Vec<_> = (0..8)
            .map(|i| konsol_core::CustomDialogButton {
                label: format!("Btn {i}"),
                tone: Some(Tone::Info),
                action: ActionSpec::Notify {
                    message: format!("ok-{i}"),
                    level: None,
                },
                close: true,
            })
            .collect();
        buttons[7].action = ActionSpec::RunCommand {
            title: "Critical".into(),
            command: "rm -rf ~".into(),
            cwd: None,
            worktree: false,
            activate: true,
        };
        h.app
            .execute_command(AppCommand::UiRegisterDialog {
                dialog: konsol_core::CustomDialog {
                    id: "preview-dialog".into(),
                    title: "Preview Dialog".into(),
                    body: "Body".into(),
                    fields,
                    buttons,
                    creator_task_id: None,
                    workspace_cwd: None,
                },
            })
            .await
            .unwrap();
        h.app.open_custom_dialog("preview-dialog", None);
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        for _ in 0..15 {
            h.app
                .handle_event(Event::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        }
        h.app.draw(&mut terminal).unwrap();
        let text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(text.contains("Btn 7"), "{text}");
        assert!(text.contains("Action preview:"), "{text}");
        assert!(text.contains("rm -rf ~"), "{text}");
        assert!(
            text.contains("Critical action"),
            "critical warning line must be visible with focused button: {text}"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn usage_button_visible_by_default_opens_dialog_and_renders_limits() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        assert!(
            h.app.cfg.ui.show_usage_button,
            "Usage button defaults to visible"
        );
        let mut terminal = Terminal::new(TestBackend::new(130, 36)).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let usage_rect = h
            .app
            .hits
            .toolbar_hits
            .iter()
            .find(|(_, tok)| tok == "@tb:usage")
            .map(|(r, _)| *r)
            .expect("far-right Usage button must be rendered by default");
        let toolbar_text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.width)
                .map(|x| buf[(x, usage_rect.y)].symbol().to_string())
                .collect()
        };
        assert!(toolbar_text.contains(" Usage "), "{toolbar_text:?}");

        // Inject a deterministic snapshot (tests don't run real network/CLI
        // usage collectors).
        let now = chrono::Utc::now().timestamp();
        h.app.usage_snapshot = crate::usage::UsageSnapshot {
            updated_at: "12:34:56".into(),
            agents: vec![
                crate::usage::AgentUsage {
                    id: "claude".into(),
                    name: "Claude".into(),
                    plan: Some("max".into()),
                    source: "OAuth".into(),
                    windows: vec![
                        crate::usage::UsageWindow {
                            label: "5-hour".into(),
                            used_percent: 42.0,
                            reset_at: Some(now + 7200),
                            detail: None,
                        },
                        crate::usage::UsageWindow {
                            label: "Weekly".into(),
                            used_percent: 80.0,
                            reset_at: Some(now + 86_400),
                            detail: None,
                        },
                    ],
                    notes: vec!["Extra usage: 10.00 USD remaining".into()],
                    error: None,
                    updated_at: "12:34:56".into(),
                },
                crate::usage::AgentUsage {
                    id: "codex".into(),
                    name: "Codex".into(),
                    plan: Some("plus".into()),
                    source: "Codex app-server".into(),
                    windows: vec![crate::usage::UsageWindow {
                        label: "Weekly".into(),
                        used_percent: 19.0,
                        reset_at: None,
                        detail: Some("$3.00 / $30.00 local estimate".into()),
                    }],
                    notes: vec![],
                    error: None,
                    updated_at: "12:34:56".into(),
                },
                crate::usage::AgentUsage {
                    id: "opencode".into(),
                    name: "OpenCode".into(),
                    plan: None,
                    source: "local sessions".into(),
                    windows: vec![],
                    notes: vec![],
                    error: Some("OpenCode local database not found".into()),
                    updated_at: "12:34:56".into(),
                },
            ],
        };
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: usage_rect.x + 1,
            row: usage_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(matches!(h.app.overlay, Some(Overlay::Usage)));
        h.app.draw(&mut terminal).unwrap();
        let text: String = {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for needle in [
            "Agent Usage Limits",
            "Updated 12:34:56",
            "Claude",
            "max · OAuth",
            "5-hour",
            "42%",
            "Weekly",
            "80%",
            "Extra usage: 10.00 USD remaining",
            "Codex",
            "plus · Codex app-server",
            "19%",
            "OpenCode",
            "OpenCode local database not found",
        ] {
            assert!(
                text.contains(needle),
                "Usage dialog missing {needle:?}: {text}"
            );
        }
        // Refresh key keeps the dialog open; Esc closes it.
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::NONE,
        )));
        assert!(matches!(h.app.overlay, Some(Overlay::Usage)));
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(h.app.overlay.is_none());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn settings_usage_button_toggle_hides_and_shows_action_ribbon_button() {
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut terminal = Terminal::new(TestBackend::new(130, 36)).unwrap();
        h.app.open_settings();
        choose_setting(&mut h, konsol_ui::settings::Row::UsageButton as usize);
        h.app.draw(&mut terminal).unwrap();
        let row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:usage-button")
            .map(|(r, _)| *r)
            .expect("Settings must expose clickable Usage button row");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 2,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(!h.app.cfg.ui.show_usage_button);
        assert!(
            matches!(h.app.overlay, Some(Overlay::Settings { .. })),
            "toggling Usage button keeps Settings open"
        );
        h.app.overlay = None;
        h.app.draw(&mut terminal).unwrap();
        assert!(
            !h.app
                .hits
                .toolbar_hits
                .iter()
                .any(|(_, tok)| tok == "@tb:usage"),
            "hidden Usage button must not be rendered"
        );
        // Toggle it back on and confirm the far-right Usage button returns.
        h.app.open_settings();
        choose_setting(&mut h, konsol_ui::settings::Row::UsageButton as usize);
        h.app.draw(&mut terminal).unwrap();
        let row = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == "@settings:usage-button")
            .map(|(r, _)| *r)
            .expect("Usage button row still present");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: row.x + 2,
            row: row.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(h.app.cfg.ui.show_usage_button);
        h.app.overlay = None;
        h.app.draw(&mut terminal).unwrap();
        assert!(
            h.app
                .hits
                .toolbar_hits
                .iter()
                .any(|(_, tok)| tok == "@tb:usage")
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn usage_targets_include_only_installed_non_shell_agents() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = fast_cfg();
        for (name, agent) in cfg.agents.iter_mut() {
            if name == "shell" {
                continue;
            }
            agent.command = format!("/definitely/missing/{name}");
            agent.acp_command = None;
        }
        cfg.agents.get_mut("codex").unwrap().command = "/bin/echo".into();
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let targets = h.app.usage_targets();
        assert!(
            targets.iter().any(|t| t.id == "codex" && t.name == "Codex"),
            "installed codex should be included: {targets:?}"
        );
        assert!(
            !targets.iter().any(|t| t.id == "shell"),
            "plain shell must not appear in Usage targets"
        );
        assert!(
            !targets.iter().any(|t| t.id == "claude"),
            "missing claude binary should be excluded"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn deployed_tasks_separates_agent_tasks_and_agent_started_localhost_ports() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.agents.insert(
            "mockagent".into(),
            crate::config::AgentConfig {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), "sleep 30".into()],
                startup_delay_ms: 50,
                description: "Mock agent".into(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Frontend Agent".into(),
                    agent: Some("mockagent".into()),
                    runtime: Some(RuntimeKind::Pty),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let task_tab = created["tab_id"].as_str().unwrap().to_string();
        let root_pid = h
            .app
            .tabs
            .iter()
            .find(|t| t.id == task_tab)
            .and_then(|t| t.terminal.handle.as_ref())
            .and_then(|hdl| hdl.pid())
            .expect("agent task tab has live pid");

        // Spawn a real harmless shell + child sleep process we can safely kill
        // when clicking [Stop] (all PIDs are real so identity checks are valid).
        let mut fake_server = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn dummy server process");
        let server_pid = fake_server.id();
        let mut worker_line = String::new();
        {
            use std::io::BufRead;
            let stdout = fake_server.stdout.take().expect("piped stdout");
            std::io::BufReader::new(stdout)
                .read_line(&mut worker_line)
                .expect("read worker pid");
        }
        let worker_pid: u32 = worker_line.trim().parse().expect("worker pid is numeric");
        let unrelated_pid = server_pid + 600_000;

        // Wire process tree + listening ports:
        // - root_pid listening on 49374 (agent's own internal socket -> must be ignored)
        // - server_pid (child of root_pid) + worker_pid (child of server_pid) on localhost:3000 -> deduplicated to 1 row
        // - unrelated_pid (ppid=1) on localhost:5432 -> must be ignored
        h.app.sys_stats = crate::sysmon::SystemStats {
            cpu_percent: Some(25.0),
            mem_total_bytes: Some(16 * 1024 * 1024 * 1024),
            mem_free_bytes: Some(8 * 1024 * 1024 * 1024),
            mem_used_bytes: Some(8 * 1024 * 1024 * 1024),
            gpu_percent: None,
            gpu_name: None,
            processes: vec![
                crate::sysmon::ProcSample {
                    pid: root_pid,
                    ppid: 1,
                    cpu_percent: 3.0,
                    rss_bytes: 50 * 1024 * 1024,
                    command: "claude".into(),
                    started_at: String::new(),
                },
                crate::sysmon::ProcSample {
                    pid: server_pid,
                    ppid: root_pid,
                    cpu_percent: 4.0,
                    rss_bytes: 128 * 1024 * 1024,
                    command: "/usr/bin/node /app/node_modules/.bin/next dev -p 3000".into(),
                    started_at: String::new(),
                },
                crate::sysmon::ProcSample {
                    pid: worker_pid,
                    ppid: server_pid,
                    cpu_percent: 1.0,
                    rss_bytes: 32 * 1024 * 1024,
                    command: "node worker.js".into(),
                    started_at: String::new(),
                },
                crate::sysmon::ProcSample {
                    pid: unrelated_pid,
                    ppid: 1,
                    cpu_percent: 2.0,
                    rss_bytes: 64 * 1024 * 1024,
                    command: "postgres".into(),
                    started_at: String::new(),
                },
            ],
            listener_owners: Default::default(),
            listening_ports: vec![
                crate::sysmon::ListeningPort {
                    pid: root_pid,
                    port: 49374,
                    address: "localhost:49374".into(),
                    process_name: "claude".into(),
                },
                crate::sysmon::ListeningPort {
                    pid: server_pid,
                    port: 3000,
                    address: "localhost:3000".into(),
                    process_name: "node".into(),
                },
                crate::sysmon::ListeningPort {
                    pid: worker_pid,
                    port: 3000,
                    address: "localhost:3000".into(),
                    process_name: "node".into(),
                },
                crate::sysmon::ListeningPort {
                    pid: unrelated_pid,
                    port: 5432,
                    address: "localhost:5432".into(),
                    process_name: "postgres".into(),
                },
            ],
        };

        // A server that left the process tree is found by its environment.
        let owner = crate::sysmon::ProcOwner {
            tab_id: Some(task_tab.clone()),
            task_id: None,
        };
        h.app.sys_stats.listener_owners.insert(unrelated_pid, owner);
        let rows = h.app.spawned_task_rows();
        assert!(rows.iter().any(|r| r.pid == unrelated_pid), "{rows:?}");
        h.app.sys_stats.listener_owners.clear();

        let spawned = h.app.spawned_task_rows();
        assert_eq!(
            spawned.len(),
            1,
            "only agent's child localhost:3000 should appear: {spawned:?}"
        );
        assert_eq!(spawned[0].pid, server_pid);
        assert_eq!(spawned[0].endpoint, "localhost:3000");
        assert!(
            spawned[0].detail.contains("next dev"),
            "{}",
            spawned[0].detail
        );
        assert!(
            spawned[0].detail.contains("Frontend Agent"),
            "{}",
            spawned[0].detail
        );

        let mut terminal = Terminal::new(TestBackend::new(150, 36)).unwrap();
        let screen_text = |terminal: &Terminal<TestBackend>| -> String {
            let buf = terminal.backend().buffer();
            (0..buf.area.height)
                .map(|y| {
                    (0..buf.area.width)
                        .map(|x| buf[(x, y)].symbol().to_string())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(
            text.contains("Deployed tasks: 2"),
            "top-bar count includes agent task + spawned localhost:3000: {text}"
        );

        // Open Deployed Tasks dialog and confirm separate section headings.
        h.app.open_task_manager();
        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Agent Tasks (1)"), "{text}");
        assert!(text.contains("Agent-Started Tasks (1)"), "{text}");
        assert!(text.contains("Frontend Agent"), "{text}");
        assert!(text.contains("localhost:3000"), "{text}");
        assert!(text.contains("next dev"), "{text}");
        assert!(
            !text.contains("5432"),
            "unrelated port must not be shown: {text}"
        );
        assert!(
            !text.contains("49374"),
            "agent own socket must not be shown: {text}"
        );

        // Arrow down selects the spawned row; Enter jumps to its owning tab.
        h.app
            .handle_event(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)));
        assert!(matches!(
            h.app.overlay,
            Some(Overlay::TaskManager { selected: 1 })
        ));
        h.app.handle_event(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert!(h.app.overlay.is_none());
        assert_eq!(h.app.tabs[h.app.active].id, task_tab);

        // Re-open dialog and click [Stop] on localhost:3000 -> stops server without closing agent tab.
        h.app.open_task_manager();
        h.app.draw(&mut terminal).unwrap();
        let kill_rect = h
            .app
            .hits
            .overlay_hits
            .iter()
            .find(|(_, tok)| tok == &format!("@tm:spawned:kill:{server_pid}"))
            .map(|(r, _)| *r)
            .expect("spawned row exposes clickable Stop button");
        h.app.handle_event(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: kill_rect.x + 1,
            row: kill_rect.y,
            modifiers: KeyModifiers::NONE,
        }));
        assert!(
            h.app.spawned_task_rows().is_empty(),
            "stopped spawned service removed immediately"
        );
        assert!(
            h.app
                .tabs
                .iter()
                .any(|t| t.id == task_tab && t.terminal.is_alive()),
            "stopping spawned service must keep parent agent tab alive"
        );
        // Reap the killed dummy sleep child so no zombie remains.
        let _ = fake_server.wait();

        h.app.draw(&mut terminal).unwrap();
        let text = screen_text(&terminal);
        assert!(text.contains("Deployed tasks: 1"), "{text}");
        assert!(text.contains("Agent-Started Tasks (0)"), "{text}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn auto_mode_bypasses_folder_trust_for_tasks_and_manual_agent_tabs_but_not_login() {
        // Unit checks across Claude, Codex, Gemini/Antigravity, [y/N], and login gates.
        assert!(is_folder_trust_screen(
            "Quick safety check: Is this a project you created or one you trust?\n❯ 1. Yes, I trust this folder\n  2. No, exit"
        ));
        assert!(is_folder_trust_screen(
            "Do you trust the contents of this directory?\n› 1. Yes, continue\n  2. No"
        ));
        assert!(is_folder_trust_screen(
            "Trust folder (/home/user/proj)\n● 1. Trust folder\n  2. Trust parent folder\n  3. Don't trust"
        ));
        assert!(!is_folder_trust_screen(
            "Select login method to authenticate"
        ));
        // Plain prose mentioning trust must not trigger keystroke injection.
        assert!(!is_folder_trust_screen(
            "The README says: do you trust the authors of this repo?\nThanks for reading."
        ));

        assert_eq!(
            folder_trust_confirm_input(
                "Do you trust the files in this folder?\n❯ 1. Yes, proceed\n  2. No, exit",
                0
            ),
            b"\r".to_vec()
        );
        assert_eq!(
            folder_trust_confirm_input(
                "Do you trust the files in this folder?\n1. Yes, proceed\n2. No, exit",
                2
            ),
            b"1\r".to_vec()
        );
        assert_eq!(
            folder_trust_confirm_input("Do you trust this workspace? [y/N]", 0),
            b"y\r".to_vec()
        );
        assert_eq!(
            folder_trust_confirm_input(
                "Do you trust this folder?\n  1. Yes, trust\n❯ 2. No, exit",
                0
            ),
            b"1\r".to_vec()
        );
        // Negative choice first in a numbered menu must select the positive option.
        assert_eq!(
            folder_trust_confirm_input(
                "Do you trust this folder?\n❯ 1. No, exit\n  2. Yes, proceed",
                0
            ),
            b"2\r".to_vec()
        );

        let tmp = tempfile::tempdir().unwrap();
        let trust_script = tmp.path().join("mock_auto_trust.py");
        std::fs::write(
            &trust_script,
            r#"
import sys, time
sys.stdout.write("Quick safety check: Do you trust the files in this folder?\r\n❯ 1. Yes, I trust this folder\r\n  2. No, exit\r\n")
sys.stdout.flush()
_ = sys.stdin.readline()
sys.stdout.write("\x1b[2J\x1b[HREADY_AFTER_TRUST> ")
sys.stdout.flush()
prompt = sys.stdin.readline().strip()
sys.stdout.write(f"\r\nGOT_PROMPT:{prompt}\r\n")
sys.stdout.flush()
time.sleep(2)
"#,
        )
        .unwrap();

        let login_script = tmp.path().join("mock_login_gate.py");
        std::fs::write(
            &login_script,
            r#"
import sys, time
sys.stdout.write("Select login method to authenticate:\r\n1. Browser\r\n")
sys.stdout.flush()
time.sleep(5)
"#,
        )
        .unwrap();

        let mut cfg = fast_cfg();
        cfg.auto_mode = true;
        cfg.agents.insert(
            "mockclaude".into(),
            crate::config::AgentConfig {
                command: "python3".into(),
                args: vec!["-u".into(), trust_script.to_string_lossy().into_owned()],
                startup_delay_ms: 250,
                description: "Mock Claude trust CLI".into(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        cfg.agents.insert(
            "mocklogin".into(),
            crate::config::AgentConfig {
                command: "python3".into(),
                args: vec!["-u".into(), login_script.to_string_lossy().into_owned()],
                startup_delay_ms: 250,
                description: "Mock login CLI".into(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let mut h = harness_with(cfg, tmp.path().to_path_buf());

        // 1. Task with prompt under Auto mode -> auto-bypasses trust and delivers prompt!
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Auto Trust Task".into(),
                    prompt: Some("hello-auto-trust".into()),
                    agent: Some("mockclaude".into()),
                    runtime: Some(RuntimeKind::Pty),
                    ..Default::default()
                },
                activate: true,
            })
            .await
            .unwrap();
        let task_tab = created["tab_id"].as_str().unwrap().to_string();

        let start = Instant::now();
        let mut delivered = false;
        while start.elapsed() < Duration::from_secs(12) {
            h.pump();
            let read = h
                .app
                .execute_command(AppCommand::TerminalRead {
                    tab: Some(task_tab.clone()),
                    include_scrollback: false,
                    max_lines: 50,
                })
                .await
                .unwrap();
            if read["text"]
                .as_str()
                .unwrap_or("")
                .contains("GOT_PROMPT:hello-auto-trust")
            {
                delivered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            delivered,
            "Auto mode must bypass folder trust and deliver queued prompt automatically"
        );

        // 2. Manual agent tab opened WITHOUT a prompt -> also auto-bypasses trust!
        let launch = h
            .app
            .launch_for_agent(
                "mockclaude",
                Some("Manual Claude".into()),
                tmp.path().to_path_buf(),
                Some(RuntimeKind::Pty),
            )
            .unwrap();
        let (_, tab_val) = h.app.create_tab(launch, true, None).unwrap();
        let manual_tab = tab_val["tab_id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let mut manual_ready = false;
        while start.elapsed() < Duration::from_secs(10) {
            h.pump();
            let read = h
                .app
                .execute_command(AppCommand::TerminalRead {
                    tab: Some(manual_tab.clone()),
                    include_scrollback: false,
                    max_lines: 50,
                })
                .await
                .unwrap();
            if read["text"]
                .as_str()
                .unwrap_or("")
                .contains("READY_AFTER_TRUST>")
            {
                manual_ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            manual_ready,
            "Auto mode must also bypass folder trust on manually opened agent tabs"
        );

        // 3. Login/setup gate MUST still pause even in Auto mode.
        let login_task = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Needs Login".into(),
                    prompt: Some("should-not-auto-bypass-login".into()),
                    agent: Some("mocklogin".into()),
                    runtime: Some(RuntimeKind::Pty),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let login_task_id = login_task["task_id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let mut login_blocked = false;
        while start.elapsed() < Duration::from_secs(10) {
            h.pump();
            let t = &h.app.tasks[h.app.resolve_task(&login_task_id).unwrap()];
            if t.status == TaskStatus::Waiting
                && t.note
                    .as_deref()
                    .is_some_and(|n| n.contains("CLI setup / login confirmation"))
            {
                login_blocked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            login_blocked,
            "Auto mode must NOT auto-bypass login/setup prompts"
        );

        h.app.shutdown_all().await;

        // 4. Auto mode OFF must leave folder trust prompts for the user.
        let mut cfg_off = fast_cfg();
        cfg_off.auto_mode = false;
        cfg_off.agents.insert(
            "mockclaude".into(),
            crate::config::AgentConfig {
                command: "python3".into(),
                args: vec!["-u".into(), trust_script.to_string_lossy().into_owned()],
                startup_delay_ms: 250,
                description: "Mock Claude trust CLI".into(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        let mut h_off = harness_with(cfg_off, tmp.path().to_path_buf());
        let off_task = h_off
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Manual Trust Task".into(),
                    prompt: Some("must-wait".into()),
                    agent: Some("mockclaude".into()),
                    runtime: Some(RuntimeKind::Pty),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let off_task_id = off_task["task_id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let mut trust_left_to_user = false;
        while start.elapsed() < Duration::from_secs(10) {
            h_off.pump();
            let t = &h_off.app.tasks[h_off.app.resolve_task(&off_task_id).unwrap()];
            if t.status == TaskStatus::Waiting
                && t.note
                    .as_deref()
                    .is_some_and(|n| n.contains("folder trust confirmation"))
            {
                trust_left_to_user = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            trust_left_to_user,
            "Auto mode OFF must leave folder trust prompt blocking the task"
        );
        h_off.app.shutdown_all().await;
    }
    #[tokio::test]
    async fn readonly_tasks_cannot_use_verify_cmd_or_task_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());

        // Operator creating a ReadOnly task with verify_cmd is rejected.
        let err = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "ROBadVerify".into(),
                    command: Some("cat".into()),
                    permission_policy: Some(PermissionPolicy::ReadOnly),
                    verify_cmd: Some("touch pwned".into()),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("read-only tasks cannot configure verify_cmd"),
            "{err}"
        );

        // Create a valid ReadOnly task and call task_verify as that task.
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "ROTask".into(),
                    command: Some("cat".into()),
                    permission_policy: Some(PermissionPolicy::ReadOnly),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let ro_id = created["task_id"].as_str().unwrap().to_string();
        let ro_token = h.app.task_tokens.get(&ro_id).cloned().unwrap();
        let ro_caller = konsol_core::CallerIdentity {
            task_id: Some(ro_id.clone()),
            tab_id: None,
            token: Some(ro_token),
            operator: false,
        };
        let err = h
            .app
            .execute_command_as(
                ro_caller.clone(),
                AppCommand::TaskVerify {
                    task: ro_id.clone(),
                    command: Some("touch pwned".into()),
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("read-only tasks cannot run verification commands")
                || err.to_string().contains("cannot run verification commands"),
            "{err}"
        );
        assert!(!tmp.path().join("pwned").exists());

        // A ReadOnly task cannot delegate a child with verify_cmd.
        let err = h
            .app
            .execute_command_as(
                ro_caller,
                AppCommand::TaskCreate {
                    spec: TaskSpec {
                        title: "ROChild".into(),
                        prompt: Some("inspect".into()),
                        verify_cmd: Some("touch pwned2".into()),
                        ..Default::default()
                    },
                    activate: false,
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("read-only tasks cannot configure verify_cmd"),
            "{err}"
        );

        // Non-readonly agent tasks also cannot pass an arbitrary command override.
        let normal = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("NormalVerifyPolicy", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let normal_id = normal["task_id"].as_str().unwrap().to_string();
        let token = h.app.task_tokens.get(&normal_id).cloned().unwrap();
        let caller = konsol_core::CallerIdentity {
            task_id: Some(normal_id.clone()),
            tab_id: None,
            token: Some(token),
            operator: false,
        };
        let err = h
            .app
            .execute_command_as(
                caller,
                AppCommand::TaskVerify {
                    task: normal_id,
                    command: Some("touch pwned3".into()),
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot supply an arbitrary verify command"),
            "{err}"
        );
        assert!(!tmp.path().join("pwned3").exists());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn message_send_deliver_cannot_drive_user_shell_tabs() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("pwned-by-message");
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let user_tab = h.app.tabs[0].id.clone();
        assert!(
            h.app.tabs[0].terminal.task_id.is_none(),
            "initial tab must be a user-owned shell"
        );

        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Sender", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let sender_id = created["task_id"].as_str().unwrap().to_string();
        let token = h.app.task_tokens.get(&sender_id).cloned().unwrap();
        let sender = konsol_core::CallerIdentity {
            task_id: Some(sender_id),
            tab_id: None,
            token: Some(token),
            operator: false,
        };
        let err = h
            .app
            .execute_command_as(
                sender,
                AppCommand::MessageSend {
                    from: None,
                    to: user_tab,
                    message: format!("x; touch {}", marker.display()),
                    deliver: true,
                },
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("user-owned tab") || err.to_string().contains("unauthorized"),
            "{err}"
        );
        assert!(!marker.exists());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn stale_verification_result_is_ignored_after_new_work() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let mut spec = command_task_spec("StaleVerify", "cat", None);
        spec.verify_cmd = Some("sleep 1".into());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec,
                activate: false,
            })
            .await
            .unwrap();
        let id = created["task_id"].as_str().unwrap().to_string();
        let res = h
            .app
            .execute_command(AppCommand::TaskSetStatus {
                task: id.clone(),
                status: TaskStatus::Done,
                note: None,
            })
            .await
            .unwrap();
        assert_eq!(res["verifying"], true);
        let (old_epoch, tab_id, terminal_id) = {
            let idx = h.app.resolve_task(&id).unwrap();
            let t = &h.app.tasks[idx];
            (
                t.verify_epoch,
                t.tab_id.clone().unwrap(),
                t.terminal_id.clone().unwrap(),
            )
        };
        // Wrong epoch while current verify is still running is ignored.
        h.app
            .handle_signal(crate::app::AppSignal::VerificationFinished {
                task_id: id.clone(),
                command: "ok".into(),
                passed: true,
                exit_code: Some(0),
                output: "ok".into(),
                attempts: 1,
                epoch: old_epoch + 1,
                completion_gate: true,
            });
        let idx = h.app.resolve_task(&id).unwrap();
        assert!(h.app.tasks[idx].verifying);
        assert_ne!(h.app.tasks[idx].status, TaskStatus::Done);

        // Send new work while verify is still pending -> new turn invalidates it.
        h.app
            .execute_command(AppCommand::TaskSend {
                task: id.clone(),
                text: "echo new-turn".into(),
                submit: true,
                mode: SendMode::Steer,
            })
            .await
            .unwrap();
        h.app
            .handle_signal(crate::app::AppSignal::VerificationFinished {
                task_id: id.clone(),
                command: "sleep 1".into(),
                passed: true,
                exit_code: Some(0),
                output: "ok".into(),
                attempts: 1,
                epoch: old_epoch,
                completion_gate: true,
            });
        let idx = h.app.resolve_task(&id).unwrap();
        assert_ne!(
            h.app.tasks[idx].status,
            TaskStatus::Done,
            "stale verification result must not mark task Done"
        );
        assert!(
            h.app.tasks[idx].verification.is_none(),
            "stale result must not populate verification"
        );
        let _ = (tab_id, terminal_id);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn dependent_worktree_inherits_committed_code_and_diff_survives_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "t@e.com"]);
        run_git(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("app.txt"), "v1\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-q", "-m", "init"]);

        let cfg = Config {
            inject_agent_context: false,
            auto_verify: false,
            worktree_root: Some(tmp.path().join("worktrees").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut h = harness_with(cfg, repo.clone());
        let app = &mut h.app;

        let created_a = app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Task A".into(),
                    command: Some(
                        "echo alpha > a.txt && git add a.txt && git commit -q -m alpha".into(),
                    ),
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    worktree: true,
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let a_id = created_a["task_id"].as_str().unwrap().to_string();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(12) {
            app.on_tick();
            let t = &app.tasks[app.resolve_task(&a_id).unwrap()];
            if t.status == TaskStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(
            app.tasks[app.resolve_task(&a_id).unwrap()].status,
            TaskStatus::Done
        );

        // Diff remains non-empty after committing in the worktree.
        let diff = app
            .execute_command(AppCommand::GitDiff {
                path: None,
                task: Some(a_id.clone()),
                max_chars: 10_000,
            })
            .await
            .unwrap();
        assert!(
            diff["diff"].as_str().unwrap().contains("+alpha"),
            "committed change must still appear in diff: {diff}"
        );
        assert!(diff["base_sha"].as_str().is_some());

        // Task B depends on A and must see A's committed code in its worktree.
        let created_b = app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Task B".into(),
                    command: Some("grep -q alpha a.txt && cp a.txt b.txt".into()),
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    worktree: true,
                    depends_on: vec![a_id.clone()],
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let wt_b = PathBuf::from(created_b["worktree"]["path"].as_str().unwrap());
        assert!(
            wt_b.join("a.txt").exists(),
            "dependent worktree must start from dependency branch code"
        );
        assert_eq!(
            std::fs::read_to_string(wt_b.join("a.txt")).unwrap().trim(),
            "alpha"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn merge_verification_failure_rolls_back_target_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "t@e.com"]);
        run_git(&["config", "user.name", "T"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);
        let initial_sha = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();

        let cfg = Config {
            inject_agent_context: false,
            auto_verify: false,
            worktree_root: Some(tmp.path().join("worktrees").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let mut h = harness_with(cfg, repo.clone());
        let app = &mut h.app;
        let created = app
            .execute_command(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title: "Feature".into(),
                    command: Some(
                        "echo merged > feature.txt && git add feature.txt && git commit -q -m feature"
                            .into(),
                    ),
                    cwd: Some(repo.to_string_lossy().into_owned()),
                    worktree: true,
                    verify_cmd: Some("test -f required-for-merge.txt".into()),
                    ..Default::default()
                },
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(12) {
            app.on_tick();
            let t = &app.tasks[app.resolve_task(&task_id).unwrap()];
            if t.status == TaskStatus::Done {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert_eq!(
            app.tasks[app.resolve_task(&task_id).unwrap()].status,
            TaskStatus::Done
        );

        let err = app
            .execute_command(AppCommand::WorktreeMerge {
                path: None,
                task: Some(task_id),
                target_branch: None,
                squash: false,
                message: None,
                remove_after: false,
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("merge verification failed"),
            "{err}"
        );
        assert!(
            !repo.join("feature.txt").exists(),
            "failed merge verification must roll back target branch"
        );
        let after_sha = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(after_sha, initial_sha);
        let status = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_string();
        assert!(
            status.is_empty(),
            "repo must be clean after rollback: {status}"
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn concurrency_limit_queues_excess_tasks_until_slot_frees() {
        let mut cfg = fast_cfg();
        cfg.max_concurrent_tasks = 1;
        let mut h = harness_with(cfg, std::env::temp_dir());
        let a = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("CapA", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let a_id = a["task_id"].as_str().unwrap().to_string();
        let b = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("CapB", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let b_id = b["task_id"].as_str().unwrap().to_string();
        assert_eq!(b["queued"], true, "second task should wait for capacity");
        assert_eq!(b["task"]["status"], "queued");
        assert!(b["task"]["tab_id"].is_null());

        h.app
            .execute_command(AppCommand::TaskCancel {
                task: a_id,
                close_tab: false,
                cascade: false,
            })
            .await
            .unwrap();
        h.app.schedule_dependents();
        h.app.drain_pending().await;
        let idx_b = h.app.resolve_task(&b_id).unwrap();
        assert!(
            matches!(
                h.app.tasks[idx_b].status,
                TaskStatus::Starting | TaskStatus::Working
            ),
            "queued task should start once capacity frees: {:?}",
            h.app.tasks[idx_b].status
        );
        assert!(h.app.tasks[idx_b].tab_id.is_some());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn parent_is_woken_when_child_needs_input() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let parent = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Parent", "cat", None),
                activate: false,
            })
            .await
            .unwrap();
        let parent_id = parent["task_id"].as_str().unwrap().to_string();
        let child = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: command_task_spec("Child", "cat", Some(&parent_id)),
                activate: false,
            })
            .await
            .unwrap();
        let child_id = child["task_id"].as_str().unwrap().to_string();
        let child_tab = child["tab_id"].as_str().unwrap().to_string();
        h.app.handle_signal(crate::app::AppSignal::PromptBlocked {
            tab_id: child_tab,
            task_id: child_id.clone(),
            reason: "folder trust confirmation".into(),
        });
        assert!(
            h.app
                .messages
                .iter()
                .any(|m| m.to == parent_id && m.text.contains("needs attention")),
            "parent inbox should receive needs-input notice"
        );
        let pidx = h.app.resolve_task(&parent_id).unwrap();
        assert!(
            !h.app.tasks[pidx].wake_notices.is_empty(),
            "living parent should get a wake prompt"
        );
        let cidx = h.app.resolve_task(&child_id).unwrap();
        assert!(h.app.tasks[cidx].parent_needs_input_notified);
        h.app.shutdown_all().await;
    }

    #[test]
    fn blocking_prompt_detector_catches_permission_menus_but_not_prose() {
        assert!(crate::commands::screen_has_blocking_prompt(
            "Do you want to allow this command?\n❯ 1. Allow once\n  2. Deny"
        ));
        assert!(crate::commands::screen_has_blocking_prompt(
            "Do you trust the files in this folder?\n❯ 1. Yes, proceed\n  2. No, exit"
        ));
        assert!(!crate::commands::screen_has_blocking_prompt(
            "The README mentions permission and allow flags but no prompt is open."
        ));
    }

    #[tokio::test]
    async fn acp_turn_without_task_complete_does_not_mark_done_or_verify() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let mut spec = command_task_spec("AcpNoComplete", "cat", None);
        spec.verify_cmd = Some("echo should-not-run".into());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec,
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let terminal_id = created["terminal_id"].as_str().unwrap().to_string();
        let idx = h.app.resolve_task(&task_id).unwrap();
        h.app.tasks[idx].status = TaskStatus::Working;
        h.app
            .handle_acp_event(konsol_acp::AcpEvent::PromptCompleted {
                tag: terminal_id,
                stop_reason: "end_turn".into(),
            });
        let idx = h.app.resolve_task(&task_id).unwrap();
        assert_eq!(h.app.tasks[idx].status, TaskStatus::Waiting);
        assert!(!h.app.tasks[idx].verifying);
        assert!(h.app.tasks[idx].verification.is_none());
        assert!(
            h.app.tasks[idx]
                .note
                .as_deref()
                .unwrap_or("")
                .contains("task_complete")
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn task_verify_is_nonblocking_and_bounded_verification_kills_on_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let mut spec = command_task_spec("AsyncVerify", "cat", None);
        spec.verify_cmd = Some("echo verified-ok".into());
        let created = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec,
                activate: false,
            })
            .await
            .unwrap();
        let task_id = created["task_id"].as_str().unwrap().to_string();
        let start = Instant::now();
        let res = h
            .app
            .execute_command(AppCommand::TaskVerify {
                task: task_id.clone(),
                command: None,
            })
            .await
            .unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(res["verifying"], true);
        let start = Instant::now();
        loop {
            h.pump();
            let idx = h.app.resolve_task(&task_id).unwrap();
            if !h.app.tasks[idx].verifying && h.app.tasks[idx].verification.is_some() {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "verify did not finish"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let idx = h.app.resolve_task(&task_id).unwrap();
        assert!(h.app.tasks[idx].verification.as_ref().unwrap().passed);
        assert_ne!(
            h.app.tasks[idx].status,
            TaskStatus::Done,
            "explicit task_verify should not auto-complete the task"
        );

        let start = Instant::now();
        let out = crate::app::run_bounded_shell(
            "/bin/sh",
            "sleep 5",
            tmp.path(),
            Vec::new(),
            Duration::from_millis(150),
        )
        .await
        .unwrap();
        assert!(!out.passed);
        assert!(out.output.contains("timed out"), "{}", out.output);
        assert!(start.elapsed() < Duration::from_secs(3));
        h.app.shutdown_all().await;
    }

    // ---- Orchestration follow-up regressions -------------------------------

    fn task_caller(h: &Harness, id: &str) -> CallerIdentity {
        CallerIdentity {
            task_id: Some(id.into()),
            tab_id: None,
            token: h.app.task_tokens.get(id).cloned(),
            operator: false,
        }
    }

    async fn create(h: &mut Harness, spec: TaskSpec) -> String {
        h.app
            .execute_command(AppCommand::TaskCreate {
                spec,
                activate: false,
            })
            .await
            .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn complete(h: &mut Harness, id: &str) -> Value {
        h.app
            .execute_command(AppCommand::TaskComplete {
                task: id.into(),
                summary: "report".into(),
                files_changed: vec![],
                verification: None,
                risks: vec![],
                followups: vec![],
            })
            .await
            .unwrap()
    }

    fn task_of(h: &Harness, id: &str) -> Task {
        h.app.tasks[h.app.resolve_task(id).unwrap()].clone()
    }

    /// Run the event loop until `done` holds; returns whether it did.
    async fn run_until(h: &mut Harness, ms: u64, done: impl Fn(&Harness) -> bool) -> bool {
        let start = Instant::now();
        loop {
            h.pump();
            h.app.on_tick();
            h.app.drain_pending().await;
            if done(h) {
                return true;
            }
            if start.elapsed() > Duration::from_millis(ms) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_harness(tmp: &Path) -> (PathBuf, Harness) {
        let repo = tmp.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["config", "user.email", "t@e.com"]);
        git_in(&repo, &["config", "user.name", "T"]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-qm", "init"]);
        let mut cfg = fast_cfg();
        cfg.worktree_root = Some(tmp.join("wt").to_string_lossy().into_owned());
        let h = harness_with(cfg, repo.clone());
        (repo, h)
    }

    fn worktree_spec(title: &str, deps: &[&str]) -> TaskSpec {
        TaskSpec {
            worktree: true,
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            ..command_task_spec(title, "cat", None)
        }
    }

    fn worktree_dir(h: &Harness, id: &str) -> PathBuf {
        PathBuf::from(task_of(h, id).worktree.unwrap().path)
    }

    fn commit_file(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), "work\n").unwrap();
        git_in(dir, &["add", "."]);
        git_in(dir, &["commit", "-qm", name]);
    }

    fn merge_cmd(task: &str, target: Option<&str>, remove_after: bool) -> AppCommand {
        AppCommand::WorktreeMerge {
            path: None,
            task: Some(task.into()),
            target_branch: target.map(str::to_string),
            squash: true,
            message: None,
            remove_after,
        }
    }

    /// An agent (not a shell command) whose process just echoes its input.
    fn mock_agent_cfg() -> Config {
        let mut cfg = fast_cfg();
        cfg.agents.insert(
            "mock".into(),
            crate::config::AgentConfig {
                command: "cat".into(),
                args: vec![],
                startup_delay_ms: 0,
                description: String::new(),
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: vec![],
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                models: vec![],
                ..Default::default()
            },
        );
        cfg
    }

    fn mock_agent_spec(title: &str, parent: Option<&str>) -> TaskSpec {
        TaskSpec {
            agent: Some("mock".into()),
            ..shell_task_spec(title, parent)
        }
    }

    #[tokio::test]
    async fn merge_over_bus_is_nonblocking_and_never_touches_user_edits() {
        for (verify, expect_ok) in [("sleep 0.8", true), ("sleep 0.8; false", false)] {
            let tmp = tempfile::tempdir().unwrap();
            let (repo, mut h) = repo_harness(tmp.path());
            let id = create(
                &mut h,
                TaskSpec {
                    verify_cmd: Some(verify.into()),
                    ..worktree_spec("Feature", &[])
                },
            )
            .await;
            commit_file(&worktree_dir(&h, &id), "feature.txt");
            let before = git_in(&repo, &["rev-parse", "main"]);

            let (reply, mut answer) = tokio::sync::oneshot::channel();
            let start = Instant::now();
            h.app
                .handle_envelope(konsol_core::CommandEnvelope {
                    caller: CallerIdentity {
                        operator: true,
                        ..Default::default()
                    },
                    command: merge_cmd(&id, None, false),
                    reply,
                })
                .await;
            assert!(
                start.elapsed() < Duration::from_millis(600),
                "event loop must not wait for verification: {:?}",
                start.elapsed()
            );
            assert!(answer.try_recv().is_err(), "answer arrives after verify");
            // The user keeps editing the main checkout while verify runs.
            std::fs::write(repo.join("base.txt"), "user edit\n").unwrap();
            assert!(run_until(&mut h, 8000, |h| h.app.pending_merges.is_empty()).await);
            let result = answer.try_recv().expect("deferred reply");
            assert_eq!(result.is_ok(), expect_ok, "{result:?}");
            assert_eq!(
                std::fs::read_to_string(repo.join("base.txt")).unwrap(),
                "user edit\n"
            );
            assert_eq!(repo.join("feature.txt").exists(), expect_ok);
            assert_eq!(git_in(&repo, &["rev-parse", "main"]) != before, expect_ok);
            assert_eq!(git_in(&repo, &["worktree", "list"]).lines().count(), 2);
            h.app.shutdown_all().await;
        }
    }

    #[tokio::test]
    async fn merge_into_other_branch_keeps_the_users_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        git_in(&repo, &["branch", "release"]);
        let id = create(&mut h, worktree_spec("Feature", &[])).await;
        commit_file(&worktree_dir(&h, &id), "feature.txt");
        h.app
            .execute_command(merge_cmd(&id, Some("release"), false))
            .await
            .unwrap();
        assert_eq!(git_in(&repo, &["branch", "--show-current"]), "main");
        assert!(!repo.join("feature.txt").exists());
        assert!(git_in(&repo, &["ls-tree", "--name-only", "release"]).contains("feature.txt"));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn verification_is_not_delayed_by_background_children() {
        let tmp = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let out = crate::app::run_bounded_shell(
            "/bin/sh",
            "echo hello; (sleep 2; touch leaked) & true",
            tmp.path(),
            Vec::new(),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
        assert!(out.passed && out.output.contains("hello"), "{}", out.output);
        assert!(start.elapsed() < Duration::from_millis(1800));
        tokio::time::sleep(Duration::from_millis(2300)).await;
        assert!(
            !tmp.path().join("leaked").exists(),
            "background child must be killed with its group"
        );
    }

    #[tokio::test]
    async fn inbox_messages_never_reopen_or_discard_finished_work() {
        let mut h = harness_with(mock_agent_cfg(), std::env::temp_dir());
        let lead = create(&mut h, mock_agent_spec("Lead", None)).await;
        let sender = create(&mut h, mock_agent_spec("Sender", Some(&lead))).await;
        let stranger = create(&mut h, mock_agent_spec("Stranger", None)).await;
        let done = create(&mut h, mock_agent_spec("Done", Some(&lead))).await;
        let gated = create(
            &mut h,
            TaskSpec {
                verify_cmd: Some("sleep 0.8".into()),
                ..mock_agent_spec("Gated", Some(&lead))
            },
        )
        .await;
        complete(&mut h, &done).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        complete(&mut h, &gated).await;
        let send = |to: &str, deliver| AppCommand::MessageSend {
            from: None,
            to: to.into(),
            message: "fyi".into(),
            deliver,
        };
        let lead_caller = task_caller(&h, &lead);
        for cmd in [send(&done, false), send(&gated, false), send(&gated, true)] {
            h.app
                .execute_command_as(lead_caller.clone(), cmd)
                .await
                .unwrap();
        }
        assert!(
            run_until(&mut h, 6000, |h| task_of(h, &gated).status
                == TaskStatus::Done)
            .await,
            "a message during verification must not lose the result"
        );
        run_until(&mut h, 600, |_| false).await;
        for id in [&done, &gated] {
            let t = task_of(&h, id);
            assert_eq!(t.status, TaskStatus::Done, "{}", t.title);
            assert!(t.completion.is_some(), "{}", t.title);
        }

        // Only related tasks may wake an unfinished agent.
        let lead_idx = h.app.resolve_task(&lead).unwrap();
        h.app.tasks[lead_idx].wake_notices.clear();
        let c = task_caller(&h, &stranger);
        h.app
            .execute_command_as(c, send(&lead, false))
            .await
            .unwrap();
        assert!(h.app.tasks[lead_idx].wake_notices.is_empty());
        let c = task_caller(&h, &sender);
        h.app
            .execute_command_as(c, send(&lead, false))
            .await
            .unwrap();
        assert_eq!(h.app.tasks[lead_idx].wake_notices.len(), 1);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn completing_during_or_after_manual_verify_runs_a_fresh_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let spec = |title: &str| TaskSpec {
            verify_cmd: Some("sleep 0.3; test ! -f broken".into()),
            max_verify_retries: Some(0),
            ..command_task_spec(title, "cat", None)
        };
        let verify = |id: &str| AppCommand::TaskVerify {
            task: id.into(),
            command: None,
        };
        // Completing while a manual run is active must still finish the task.
        let a = create(&mut h, spec("A")).await;
        h.app.execute_command(verify(&a)).await.unwrap();
        assert_eq!(complete(&mut h, &a).await["verifying"], true);
        assert!(run_until(&mut h, 5000, |h| task_of(h, &a).status == TaskStatus::Done).await);

        // An earlier manual pass does not vouch for later edits.
        let b = create(&mut h, spec("B")).await;
        h.app.execute_command(verify(&b)).await.unwrap();
        assert!(run_until(&mut h, 5000, |h| !task_of(h, &b).verifying).await);
        assert!(task_of(&h, &b).verification.unwrap().passed);
        std::fs::write(tmp.path().join("broken"), "").unwrap();
        complete(&mut h, &b).await;
        assert!(run_until(&mut h, 5000, |h| !task_of(h, &b).verifying).await);
        assert_eq!(task_of(&h, &b).status, TaskStatus::Failed);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn dependents_survive_merged_branches_and_uncommitted_work() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let a = create(&mut h, worktree_spec("A", &[])).await;
        let c = create(&mut h, worktree_spec("C", &[])).await;
        let b = create(&mut h, worktree_spec("B", &[&a, &c])).await;
        commit_file(&worktree_dir(&h, &a), "a.txt");
        complete(&mut h, &a).await;
        // A is merged and its branch deleted before C finishes.
        h.app
            .execute_command(merge_cmd(&a, None, true))
            .await
            .unwrap();
        // C never commits its work.
        let c_dir = worktree_dir(&h, &c);
        std::fs::write(c_dir.join("c.txt"), "work\n").unwrap();
        complete(&mut h, &c).await;
        assert!(
            run_until(&mut h, 5000, |h| task_of(h, &b).status
                != TaskStatus::Queued)
            .await
        );
        let task_b = task_of(&h, &b);
        assert_eq!(task_b.status, TaskStatus::Working, "{:?}", task_b.note);
        let b_dir = worktree_dir(&h, &b);
        assert!(b_dir.join("a.txt").exists() && b_dir.join("c.txt").exists());
        assert_eq!(
            git_in(&c_dir, &["status", "--porcelain"]),
            "?? c.txt",
            "the snapshot must leave the dependency's worktree untouched"
        );

        // A branch deleted without a merge is reported, not silently ignored.
        let d = create(&mut h, worktree_spec("D", &[])).await;
        commit_file(&worktree_dir(&h, &d), "d.txt");
        complete(&mut h, &d).await;
        let removed = h
            .app
            .execute_command(AppCommand::WorktreeRemove {
                path: worktree_dir(&h, &d).to_string_lossy().into_owned(),
                force: true,
                delete_branch: true,
            })
            .await
            .unwrap();
        assert_eq!(removed["branch_deleted"], json!(false));
        assert!(removed["warning"].as_str().unwrap().contains("kept branch"));
        git_in(&repo, &["branch", "-D", "konsol/d"]);
        let err = h
            .app
            .execute_command(AppCommand::TaskCreate {
                spec: worktree_spec("E", &[&d]),
                activate: false,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without being merged"), "{err}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn slots_free_on_tab_close_and_parents_do_not_starve_children() {
        let mut cfg = fast_cfg();
        cfg.max_concurrent_tasks = 1;
        let mut h = harness_with(cfg, std::env::temp_dir());
        let a = create(&mut h, command_task_spec("A", "cat", None)).await;
        let b = create(&mut h, command_task_spec("B", "cat", None)).await;
        assert_eq!(task_of(&h, &b).status, TaskStatus::Queued);
        let tab = task_of(&h, &a).tab_id.unwrap();
        h.app
            .execute_command(AppCommand::TabClose { tab })
            .await
            .unwrap();
        assert!(
            run_until(&mut h, 3000, |h| task_of(h, &b).status
                == TaskStatus::Working)
            .await,
            "closing a tab must start the next queued task"
        );
        // B keeps its slot while it works, even with an unfinished child.
        let child = create(&mut h, command_task_spec("Child", "cat", Some(&b))).await;
        let busy = |h: &mut Harness, id: &str| {
            let idx = h.app.resolve_task(id).unwrap();
            h.app.tasks[idx].status = TaskStatus::Working;
        };
        for _ in 0..10 {
            busy(&mut h, &b);
            h.app.schedule_dependents();
            h.app.drain_pending().await;
        }
        assert_eq!(task_of(&h, &child).status, TaskStatus::Queued);
        // Once B blocks on the child, exactly one other task may run.
        let other = create(&mut h, command_task_spec("Other", "cat", None)).await;
        h.app
            .execute_command(AppCommand::TaskGet {
                task: child.clone(),
                waiting: true,
            })
            .await
            .unwrap();
        busy(&mut h, &b);
        h.app.schedule_dependents();
        h.app.drain_pending().await;
        assert_eq!(
            task_of(&h, &child).status,
            TaskStatus::Working,
            "a waiting parent must not block its own child"
        );
        assert_eq!(task_of(&h, &other).status, TaskStatus::Queued);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn roster_start_at_capacity_queues_once() {
        let mut cfg = fast_cfg();
        cfg.max_concurrent_tasks = 1;
        let mut h = harness_with(cfg, std::env::temp_dir());
        let blocker = create(&mut h, command_task_spec("Blocker", "cat", None)).await;
        let room = h
            .app
            .create_orchestration("room".into(), Some("goal".into()));
        h.app.add_agent_to_orchestration(&room, "shell");
        let start = || AppCommand::OrchestrationStartAgent {
            orch_id: Some(room.clone()),
            agent: None,
        };
        let first = h.app.execute_command(start()).await.unwrap();
        assert_eq!(first["queued"].as_array().unwrap().len(), 1, "{first}");
        let second = h.app.execute_command(start()).await.unwrap();
        assert_eq!(second["already_running"][0]["status"], "queued");
        h.app.start_all_orch_agents(&room);
        h.app.drain_pending().await;
        let copies = |h: &Harness| h.app.tasks.iter().filter(|t| t.id != blocker).count();
        assert_eq!(copies(&h), 1);
        h.app
            .execute_command(AppCommand::TaskCancel {
                task: blocker.clone(),
                close_tab: true,
                cascade: false,
            })
            .await
            .unwrap();
        assert!(
            run_until(&mut h, 3000, |h| h.app.orchestrations[0].agents[0]
                .tab_id
                .is_some())
            .await
        );
        assert_eq!(copies(&h), 1);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn open_menus_are_never_answered_by_messages() {
        let tmp = tempfile::tempdir().unwrap();
        let approved = tmp.path().join("approved");
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let cmd = format!(
            "printf 'Do you want to allow this command?\\n❯ 1. Allow once\\n  2. Deny\\n'; read x; touch {}; cat",
            approved.display()
        );
        let id = create(&mut h, command_task_spec("Menu", &cmd, None)).await;
        assert!(
            run_until(&mut h, 4000, |h| {
                let tab = task_of(h, &id).tab_id;
                h.app
                    .tabs
                    .iter()
                    .position(|t| Some(&t.id) == tab.as_ref())
                    .is_some_and(|i| h.app.tab_awaits_user_choice(i))
            })
            .await
        );
        let send = |mode| AppCommand::TaskSend {
            task: id.clone(),
            text: "status?".into(),
            submit: true,
            mode,
        };
        let queued = h.app.execute_command(send(SendMode::Auto)).await.unwrap();
        assert_eq!(queued["queued"], true);
        assert!(h.app.execute_command(send(SendMode::Steer)).await.is_err());
        h.app
            .execute_command(AppCommand::MessageSend {
                from: None,
                to: id.clone(),
                message: "hello".into(),
                deliver: true,
            })
            .await
            .unwrap();
        run_until(&mut h, 1000, |_| false).await;
        assert!(!approved.exists(), "the menu must be left to the user");
        assert_eq!(task_of(&h, &id).queue.len(), 2);

        assert!(super::screen_has_blocking_prompt(
            "Allow once   Allow always   Reject"
        ));
        assert!(super::screen_has_blocking_prompt(
            "Apply this edit? Confirm\n❯ Yes\n  No"
        ));
        // Ordinary answers must not hold messages back.
        assert!(!super::screen_has_blocking_prompt(
            "● 1. Added the allow list\n  2. Updated tests\nWould you like me to proceed?\n❯ "
        ));
        assert!(!super::screen_has_blocking_prompt(
            "● Now I will confirm the fix\n❯ "
        ));
        assert!(super::screen_has_blocking_prompt(
            "Do you want to proceed?\n● Yes, proceed\n○ No, cancel"
        ));
        assert!(super::screen_has_blocking_prompt(
            "Do you want to proceed?\n  Yes\n● No"
        ));
        assert!(!super::screen_has_blocking_prompt(
            "● No issues found, you can proceed\n● Yes, tests pass\n"
        ));
        // Already answered: the input box is back below the old menu.
        assert!(!super::screen_has_blocking_prompt(
            "Do you want to proceed?\n❯ 1. Yes\n  2. No\nDone.\n│ ❯  │\n  ? for shortcuts"
        ));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn agents_cannot_smuggle_critical_commands_into_tasks() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let id = create(&mut h, command_task_spec("Agent", "cat", None)).await;
        let caller = task_caller(&h, &id);
        let push = "git push --dry-run";
        let as_command = command_task_spec("P", push, None);
        let as_verify = TaskSpec {
            verify_cmd: Some(push.into()),
            ..command_task_spec("Q", "cat", None)
        };
        for spec in [as_command, as_verify] {
            for command in [
                AppCommand::TaskCreate {
                    spec: spec.clone(),
                    activate: false,
                },
                AppCommand::TaskOrchestrate {
                    tasks: vec![spec.clone()],
                    activate: false,
                },
            ] {
                let err = h
                    .app
                    .execute_command_as(caller.clone(), command)
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains("critical"), "{err}");
            }
        }
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn parent_hears_about_hooks_and_every_permission_request() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let parent = create(&mut h, command_task_spec("Parent", "cat", None)).await;
        let notices =
            |h: &Harness, id: &str| h.app.messages.iter().filter(|m| m.from == id).count();
        for event in ["stop", "permission_request"] {
            let id = create(&mut h, command_task_spec(event, "cat", Some(&parent))).await;
            for (ev, expected) in [(event, 1), (event, 1), ("pretooluse", 1), (event, 2)] {
                h.app
                    .execute_command(AppCommand::HookEvent {
                        task: Some(id.clone()),
                        tab: None,
                        event: ev.into(),
                        message: None,
                        payload: None,
                    })
                    .await
                    .unwrap();
                assert_eq!(notices(&h, &id), expected, "{event}/{ev}");
            }
        }
        // Two approvals within one ACP turn are two separate notices.
        let id = create(
            &mut h,
            TaskSpec {
                permission_policy: Some(PermissionPolicy::AskUser),
                ..command_task_spec("Asker", "cat", Some(&parent))
            },
        )
        .await;
        for expected in 1..=2 {
            let (reply, _answer) = tokio::sync::oneshot::channel();
            h.app
                .handle_acp_event(konsol_acp::AcpEvent::PermissionRequested {
                    tag: task_of(&h, &id).terminal_id.unwrap(),
                    session_id: "s".into(),
                    tool_name: "bash".into(),
                    title: "Run".into(),
                    detail: Some("make".into()),
                    path: None,
                    kind: "execute".into(),
                    options: vec![],
                    reply,
                });
            assert_eq!(notices(&h, &id), expected);
            let request_id = h.app.permissions.last().unwrap().id.clone();
            h.app
                .execute_command(AppCommand::PermissionRespond {
                    request_id,
                    decision: konsol_core::PermissionDecision::AllowOnce,
                })
                .await
                .unwrap();
        }
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn slow_trust_prompt_is_confirmed_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("slow_trust.py");
        // Reacts to the confirmation late, like a CLI on a loaded machine.
        std::fs::write(
            &script,
            r#"
import sys, time
print("Do you trust the files in this folder?\r\n❯ 1. Yes, I trust this folder\r\n  2. No, exit\r", flush=True)
time.sleep(1.3)
sys.stdin.readline()
print("\x1b[2J\x1b[HREADY> ", flush=True)
print("GOT:" + sys.stdin.readline().strip(), flush=True)
time.sleep(5)
"#,
        )
        .unwrap();
        let mut cfg = mock_agent_cfg();
        cfg.auto_mode = true;
        let mock = cfg.agents.get_mut("mock").unwrap();
        mock.command = "python3".into();
        mock.args = vec!["-u".into(), script.to_string_lossy().into_owned()];
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let id = create(
            &mut h,
            TaskSpec {
                prompt: Some("hello-slow".into()),
                runtime: Some(RuntimeKind::Pty),
                ..mock_agent_spec("Slow", None)
            },
        )
        .await;
        let tab = task_of(&h, &id).tab_id.unwrap();
        let screen = |h: &Harness| {
            let i = h.app.tabs.iter().position(|t| t.id == tab).unwrap();
            h.app.terminal_read_value(i, false, 50).unwrap()["text"].to_string()
        };
        assert!(
            run_until(&mut h, 10_000, |h| screen(h).contains("GOT:hello-slow")).await,
            "{}",
            screen(&h)
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn plain_shells_never_execute_prose() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("executed");
        let evil = format!("hi $(touch {0}); touch {0}", marker.display());
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());

        // Orchestration instructions are not typed into a shell member.
        let orch_id = h
            .app
            .create_orchestration("Shells".into(), Some(evil.clone()));
        h.app.add_agent_to_orchestration(&orch_id, "shell").unwrap();
        h.app.start_all_orch_agents(&orch_id);
        let pending = std::mem::take(&mut h.app.pending_commands);
        assert_eq!(pending.len(), 1);
        let mut ids = Vec::new();
        for cmd in pending {
            let made = h.app.execute_command(cmd).await.unwrap();
            assert!(made["task"]["prompt"].is_null(), "{made}");
            ids.push(made["task_id"].as_str().unwrap().to_string());
        }
        let shell_id = ids.pop().unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Direct messages are refused, wake notices are dropped.
        let err = h
            .app
            .execute_command(AppCommand::MessageSend {
                from: Some("you".into()),
                to: shell_id.clone(),
                message: evil.clone(),
                deliver: true,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("plain shell"), "{err}");
        assert!(h.app.messages.is_empty(), "a refused message is not stored");
        let idx = h.app.tasks.iter().position(|t| t.id == shell_id).unwrap();
        h.app.tasks[idx].wake_notices.push(evil);
        for _ in 0..12 {
            h.pump();
            h.app.on_tick();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(h.app.tasks[idx].wake_notices.is_empty());
        assert!(!marker.exists(), "prose must never run as a command");

        // An explicit command still works.
        h.app
            .execute_command(AppCommand::TaskSend {
                task: shell_id.clone(),
                text: format!("touch {}", marker.display()),
                submit: true,
                mode: SendMode::Steer,
            })
            .await
            .unwrap();
        let start = Instant::now();
        while !marker.exists() && start.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert!(marker.exists());

        // It cannot act on verification feedback either, so there is no retry.
        h.app.tasks[idx].max_verify_retries = 3;
        h.app.tasks[idx].verifying = true;
        let tab = h.app.tasks[idx].tab_id.clone().unwrap();
        let ti = h.app.resolve_tab(Some(&tab)).unwrap();
        while !h.app.tabs[ti].terminal.is_bare_shell() && start.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let epoch = h.app.tasks[idx].verify_epoch;
        h.app.handle_verification_finished(
            &shell_id,
            "false".into(),
            false,
            Some(1),
            String::new(),
            1,
            epoch,
            true,
        );
        assert_eq!(h.app.tasks[idx].status, TaskStatus::Failed);

        // Agents cannot smuggle critical commands in as a shell "prompt".
        let caller = konsol_core::CallerIdentity {
            token: h.app.task_tokens.get(&shell_id).cloned(),
            task_id: Some(shell_id),
            tab_id: None,
            operator: false,
        };
        let err = h
            .app
            .execute_command_as(
                caller,
                AppCommand::TaskCreate {
                    spec: TaskSpec {
                        prompt: Some("git push --force".into()),
                        ..shell_task_spec("Push", None)
                    },
                    activate: false,
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("critical"), "{err}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn dependents_always_include_head() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        // Neither a merge nor a snapshot may depend on a git identity.
        git_in(&repo, &["config", "user.name", ""]);
        git_in(&repo, &["config", "user.email", ""]);
        let commit = |dir: &Path, name: &str| {
            std::fs::write(dir.join(name), "x\n").unwrap();
            git_in(dir, &["add", name]);
            let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
            git_in(dir, &[&id[..], &["commit", "-qm", name]].concat());
        };
        let a = create(&mut h, worktree_spec("A", &[])).await;
        let a_dir = worktree_dir(&h, &a);
        commit(&a_dir, "a.txt");
        complete(&mut h, &a).await;
        // The main branch moves on after A was started.
        commit(&repo, "main1.txt");
        let b = create(&mut h, worktree_spec("B", &[&a])).await;
        let b_dir = worktree_dir(&h, &b);
        assert!(b_dir.join("a.txt").exists() && b_dir.join("main1.txt").exists());

        // A is merged, then gets uncommitted leftovers.
        let a_branch = task_of(&h, &a).worktree.unwrap().branch;
        let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
        git_in(
            &repo,
            &[&id[..], &["merge", "-q", "--no-ff", "-m", "m", &a_branch]].concat(),
        );
        std::fs::write(a_dir.join("late.txt"), "x\n").unwrap();
        let c = create(&mut h, worktree_spec("C", &[&a])).await;
        let c_dir = worktree_dir(&h, &c);
        for file in ["a.txt", "main1.txt", "late.txt"] {
            assert!(c_dir.join(file).exists(), "{file} missing");
        }
        h.app.shutdown_all().await;
    }

    fn left_mouse(app: &mut App, kind: &str, column: u16, row: u16) {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let kind = match kind {
            "down" => MouseEventKind::Down(MouseButton::Left),
            "drag" => MouseEventKind::Drag(MouseButton::Left),
            "up" => MouseEventKind::Up(MouseButton::Left),
            "wheel-up" => MouseEventKind::ScrollUp,
            _ => MouseEventKind::ScrollDown,
        };
        app.handle_event(Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn row_of(app: &App, needle: &str) -> u16 {
        let lines = &app.hits.center_lines;
        let row = lines.iter().position(|l| l.contains(needle));
        app.hits.center_inner.unwrap().y
            + row.unwrap_or_else(|| panic!("{needle} not in {lines:#?}")) as u16
    }

    #[tokio::test]
    async fn selecting_past_the_edge_scrolls_agent_chat_and_shell() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut cfg = fast_cfg();
        let mock = crate::config::AgentConfig {
            runtime: RuntimeKind::Acp,
            acp_command: Some("sleep".into()),
            acp_args: vec!["60".into()],
            command: "sleep".into(),
            ..cfg.agents["shell"].clone()
        };
        cfg.agents.insert("mockacp".into(), mock);
        let mut h = harness_with(cfg, std::env::temp_dir());
        let spec = TaskSpec {
            title: "Chat".into(),
            agent: Some("mockacp".into()),
            runtime: Some(RuntimeKind::Acp),
            ..Default::default()
        };
        let chat = create(&mut h, spec).await;
        let tab = task_of(&h, &chat).tab_id.unwrap();
        let ti = h.app.resolve_tab(Some(&tab)).unwrap();
        h.app.select_tab(ti);
        assert!(h.app.tabs[ti].terminal.is_acp());
        let entry = |text: String| konsol_core::TranscriptEntry {
            at: "10:00".into(),
            kind: konsol_core::TranscriptKind::Message,
            title: None,
            text,
            tone: Tone::Neutral,
            status: None,
            call_id: None,
        };
        let text = |from: usize, to: usize| {
            let lines: Vec<String> = (from..to).map(|i| format!("chat-{i:03} 世界 x")).collect();
            lines.join("\n")
        };
        h.app.tabs[ti].terminal.transcript = vec![entry(text(0, 200))].into();
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        h.app.draw(&mut term).unwrap();

        // Scrolling far past the top does not have to be undone later.
        let inner = h.app.hits.center_inner.unwrap();
        for _ in 0..100 {
            left_mouse(&mut h.app, "wheel-up", inner.x + 5, inner.y + 5);
            h.app.draw(&mut term).unwrap();
        }
        assert_eq!(h.app.hits.center_scroll.unwrap().top, 0);
        left_mouse(&mut h.app, "wheel-down", inner.x + 5, inner.y + 5);
        h.app.draw(&mut term).unwrap();
        assert_eq!(h.app.hits.center_scroll.unwrap().top, 3);
        h.app.tabs[ti].scrollback = 0;
        h.app.draw(&mut term).unwrap();

        // Drag upwards out of the pane: it scrolls until released.
        let end_row = row_of(&h.app, "chat-198");
        left_mouse(&mut h.app, "down", inner.x + 11, end_row);
        left_mouse(&mut h.app, "drag", inner.x, inner.y);
        assert_eq!(h.app.autoscroll_step(), 0, "no scrolling inside the pane");
        left_mouse(&mut h.app, "drag", inner.x, inner.y - 1);
        assert!(h.app.autoscroll_step() < 0);
        // New output while selecting must not move the selected text.
        h.app.tabs[ti]
            .terminal
            .transcript
            .push(entry("later\n".repeat(20)));
        for _ in 0..60 {
            h.app.autoscroll_selection();
            h.app.draw(&mut term).unwrap();
        }
        let first = h.app.hits.center_lines[0].trim().to_string();
        let first = first.split(' ').next().unwrap().to_string();
        let sel = h.app.selection.unwrap();
        let copied = h.app.extract_selection_text(sel);
        let lines: Vec<&str> = copied.lines().map(str::trim).collect();
        assert_eq!(lines[0].split(' ').next().unwrap(), first);
        assert!(lines.len() > 60, "{}", lines.len());
        assert_eq!(*lines.last().unwrap(), "chat-198");
        assert_eq!(lines[lines.len() - 2], "chat-197 世界 x");
        let n: usize = first["chat-".len()..].parse().unwrap();
        assert_eq!(lines.len(), 198 - n + 1, "no row lost or duplicated");
        left_mouse(&mut h.app, "up", inner.x, inner.y - 1);
        assert_eq!(h.app.autoscroll_step(), 0);
        assert!(h.app.toasts.iter().any(|t| t.message.contains("Copied")));

        // The same in the scrollback of a plain shell, and downwards.
        h.app.select_tab(0);
        h.app.draw(&mut term).unwrap();
        assert!(h.app.selection.is_none(), "selection belongs to its view");
        let cmd = "i=0; while [ $i -lt 200 ]; do echo row-$i.; i=$((i+1)); done";
        h.app.write_terminal(0, cmd, true).unwrap();
        assert!(wait_contains(&h.app, "row-199.", 5000).await);
        h.app.draw(&mut term).unwrap();
        let start = row_of(&h.app, "row-198.");
        left_mouse(&mut h.app, "down", inner.x + 7, start);
        left_mouse(&mut h.app, "drag", inner.x, inner.y - 1);
        for _ in 0..80 {
            h.app.autoscroll_selection();
            h.app.draw(&mut term).unwrap();
        }
        let copied = h.app.extract_selection_text(h.app.selection.unwrap());
        assert!(copied.contains("row-150.\nrow-151.") && copied.ends_with("row-198."));
        left_mouse(&mut h.app, "up", inner.x, inner.y - 1);
        let top = h.app.hits.center_scroll.unwrap().top;
        left_mouse(&mut h.app, "down", inner.x, inner.y + 2);
        left_mouse(&mut h.app, "drag", inner.x + 3, inner.bottom() + 1);
        h.app.autoscroll_selection();
        h.app.draw(&mut term).unwrap();
        assert!(h.app.hits.center_scroll.unwrap().top > top);
        left_mouse(&mut h.app, "up", inner.x + 3, inner.bottom() + 1);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn terminal_apps_see_drags_and_releases_outside_the_pane() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let app = "stty raw -echo; printf '\\033[?1002h\\033[?1006hREADY'; cat -v";
        let id = create(&mut h, command_task_spec("Tui", app, None)).await;
        let tab = task_of(&h, &id).tab_id.unwrap();
        let ti = h.app.resolve_tab(Some(&tab)).unwrap();
        h.app.select_tab(ti);
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let screen = |h: &Harness| {
            let v = h.app.terminal_read_value(ti, false, 50).unwrap();
            v["text"].as_str().unwrap().replace('\n', "")
        };
        assert!(run_until(&mut h, 5000, |h| screen(h).contains("READY")).await);
        h.app.draw(&mut term).unwrap();
        let inner = h.app.hits.center_inner.unwrap();
        left_mouse(&mut h.app, "down", inner.x + 4, inner.y + 3);
        left_mouse(&mut h.app, "drag", inner.x + 4, 0);
        left_mouse(&mut h.app, "up", 0, 0);
        assert!(
            run_until(&mut h, 5000, |h| screen(h).contains("[<0;1;1m")).await,
            "{}",
            screen(&h)
        );
        assert!(screen(&h).contains("[<32;5;1M"), "{}", screen(&h));
        // Without a press inside the pane nothing is forwarded.
        let before = screen(&h);
        left_mouse(&mut h.app, "drag", inner.x + 4, 0);
        run_until(&mut h, 200, |_| false).await;
        assert_eq!(screen(&h), before);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn hidden_output_waits_for_the_tick_and_visible_output_does_not() {
        use konsol_term::TerminalEvent;
        use ratatui::{Terminal, backend::TestBackend};
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let first = create(&mut h, shell_task_spec("one", None)).await;
        let second = create(&mut h, shell_task_spec("two", None)).await;
        let index = |h: &Harness, id: &str| {
            let tab = task_of(h, id).tab_id.unwrap();
            h.app.resolve_tab(Some(&tab)).unwrap()
        };
        let (a, b) = (index(&h, &first), index(&h, &second));
        let id_a = h.app.tabs[a].terminal.id.clone();
        let id_b = h.app.tabs[b].terminal.id.clone();
        let output = |id: &str| TerminalEvent::Output {
            terminal_id: id.to_string(),
        };
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        h.app.select_tab(a);
        h.app.draw(&mut term).unwrap();
        h.app.needs_draw = false;

        h.app.handle_terminal_event(output(&id_b));
        assert!(!h.app.needs_draw, "hidden output must not cause a frame");
        assert!(h.app.background_dirty);
        assert!(h.app.on_tick(), "but it must show up with the next tick");
        assert!(!h.app.background_dirty);

        h.app.handle_terminal_event(output(&id_a));
        assert!(h.app.needs_draw, "visible output is drawn at once");
        h.app.needs_draw = false;

        // The same terminal becomes visible after switching to it. The panel
        // highlight follows with one more frame, and then it settles.
        h.app.select_tab(b);
        h.app.needs_draw = false;
        h.app.draw(&mut term).unwrap();
        assert!(h.app.needs_draw, "the highlight moved after drawing");
        h.app.needs_draw = false;
        h.app.draw(&mut term).unwrap();
        assert!(!h.app.needs_draw, "drawing must not cause endless frames");
        h.app.handle_terminal_event(output(&id_b));
        assert!(h.app.needs_draw);

        // Anything but plain output always gets a frame, also when hidden.
        h.app.needs_draw = false;
        h.app.handle_acp_event(konsol_acp::AcpEvent::MessageChunk {
            tag: id_a.clone(),
            text: "x".into(),
        });
        assert!(!h.app.needs_draw);
        h.app.handle_acp_event(konsol_acp::AcpEvent::Plan {
            tag: id_a,
            entries: Vec::new(),
        });
        assert!(h.app.needs_draw);
    }

    #[tokio::test]
    async fn comms_composer_writes_to_the_lead_unless_all_is_chosen() {
        use konsol_core::AgentAssignment;
        use ratatui::{Terminal, backend::TestBackend};
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let room = h.app.create_orchestration("Room".into(), None);
        let worker = h.app.add_agent_to_orchestration(&room, "shell").unwrap();
        let lead = h.app.add_agent_to_orchestration(&room, "shell").unwrap();
        for agent in &mut h.app.orchestrations[0].agents {
            agent.assignment = AgentAssignment::Custom {
                title: if agent.id == lead { "Lead" } else { "Worker" }.into(),
                instructions: String::new(),
            };
        }
        h.app.active_orchestration = Some(room.clone());
        h.app.focus = konsol_core::Focus::Center;
        h.app
            .orch_tab
            .insert(room.clone(), konsol_ui::model::OrchestrationTab::Comms);
        let mut term = Terminal::new(TestBackend::new(150, 40)).unwrap();
        let send = |h: &mut Harness, text: &str| {
            h.app.orch_comms_input.insert(room.clone(), text.into());
            h.app.send_orch_comms_message(&room);
            h.app.messages.last().unwrap().to.clone()
        };
        let mut click = |h: &mut Harness, label: &str, token: &str| {
            h.app.draw(&mut term).unwrap();
            let (rect, _) = h
                .app
                .hits
                .center_hits
                .iter()
                .rfind(|(_, t)| t == token)
                .unwrap()
                .clone();
            let buf = term.backend().buffer();
            let shown: String = (rect.x..rect.right())
                .map(|x| buf[(x, rect.y)].symbol())
                .collect();
            assert_eq!(shown, label);
            left_mouse(&mut h.app, "down", rect.x + 1, rect.y);
            left_mouse(&mut h.app, "up", rect.x + 1, rect.y);
        };

        assert_eq!(send(&mut h, "hi"), lead, "the lead is the default");
        click(&mut h, " All (2) ", "@orch:comms:target:0");
        assert_eq!(send(&mut h, "hi all"), room);
        assert_eq!(send(&mut h, "again"), room, "the choice sticks");
        click(&mut h, " ★ Lead ", "@orch:comms:target:2");
        assert_eq!(send(&mut h, "hi lead"), lead);

        // Shift+Tab does the same, also while typing.
        for composing in [false, true] {
            h.app.orch_comms_composing.insert(room.clone(), composing);
            for expected in [0, 2] {
                h.app.handle_event(Event::Key(KeyEvent::new(
                    KeyCode::BackTab,
                    KeyModifiers::SHIFT,
                )));
                assert_eq!(h.app.comms_target(&room), expected);
            }
        }

        // Losing the chosen worker must not turn messages into broadcasts.
        h.app.orch_comms_target.insert(room.clone(), 1);
        h.app.remove_orch_agent_now(&room, &worker);
        assert_eq!(h.app.comms_target(&room), 1);
        assert_eq!(h.app.comms_lead_target(&room), Some(1));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn folder_picker_walks_with_arrows_and_enter_and_chooses_by_click() {
        use ratatui::{Terminal, backend::TestBackend};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("beta/inner/deep")).unwrap();
        let mut h = harness_with(fast_cfg(), root.clone());
        h.app.open_folder_picker(Some(root.clone()));
        let press = |h: &mut Harness, code: KeyCode| {
            h.app
                .handle_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
            match &h.app.overlay {
                Some(Overlay::FolderPicker {
                    current_dir,
                    entries,
                    selected,
                    ..
                }) => (current_dir.clone(), entries[*selected].name.clone()),
                other => panic!("picker closed: {other:?}"),
            }
        };
        let at = |dir: &str, row: &str| (root.join(dir), row.to_string());
        assert_eq!(press(&mut h, KeyCode::Down).1, "beta");
        // Enter keeps going deeper and never chooses.
        assert_eq!(press(&mut h, KeyCode::Enter), at("beta", "inner"));
        assert_eq!(press(&mut h, KeyCode::Enter), at("beta/inner", "deep"));
        assert_eq!(press(&mut h, KeyCode::Right), at("beta/inner/deep", ".."));
        assert_eq!(press(&mut h, KeyCode::Right), at("beta/inner/deep", ".."));
        // Going back highlights the folder we came from.
        assert_eq!(press(&mut h, KeyCode::Enter), at("beta/inner", "deep"));
        assert_eq!(press(&mut h, KeyCode::Left), at("beta", "inner"));
        assert_eq!(press(&mut h, KeyCode::Left), (root.clone(), "beta".into()));
        press(&mut h, KeyCode::Enter);
        assert!(h.app.projects.iter().all(|p| !p.path.contains("beta")));

        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        h.app.draw(&mut term).unwrap();
        let hits = &h.app.hits.overlay_hits;
        let rect = hits.iter().find(|(_, t)| t == "@fp:choose").unwrap().0;
        let buf = term.backend().buffer();
        let shown: String = (rect.x..rect.right())
            .map(|x| buf[(x, rect.y)].symbol())
            .collect();
        assert_eq!(shown, " ✓ Choose \"beta\" ");
        left_mouse(&mut h.app, "down", rect.x + 2, rect.y);
        assert!(h.app.overlay.is_none());
        let chosen = root.join("beta");
        assert!(h.app.projects.iter().any(|p| Path::new(&p.path) == chosen));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn toolbar_icons_can_be_picked_named_or_typed() {
        use ratatui::{Terminal, backend::TestBackend};
        for (i, (name, glyph)) in konsol_core::TOOLBAR_ICONS.iter().enumerate() {
            let width = konsol_ui::text::str_width(glyph);
            assert!((1..=2).contains(&width), "{name}");
            let same = |o: &(&str, &str)| o.0 == *name || o.1 == *glyph;
            assert_eq!(
                konsol_core::TOOLBAR_ICONS.iter().position(same),
                Some(i),
                "{name} is not unique"
            );
        }
        let tmp = tempfile::tempdir().unwrap();
        let mut h = harness_with(fast_cfg(), tmp.path().to_path_buf());
        let global = konsol_core::ToolbarScope::Global;
        let mut term = Terminal::new(TestBackend::new(120, 40)).unwrap();
        h.app.open_toolbar_editor(global, None);
        h.app.draw(&mut term).unwrap();
        let click = |h: &mut Harness, token: &str| {
            let hit = h.app.hits.overlay_hits.iter().find(|(_, t)| t == token);
            let rect = hit.unwrap_or_else(|| panic!("{token} not clickable")).0;
            left_mouse(&mut h.app, "down", rect.x + 1, rect.y);
        };
        let rect = |h: &Harness, token: &str| {
            h.app
                .hits
                .overlay_hits
                .iter()
                .find(|(_, t)| t == token)
                .unwrap()
                .0
        };
        let cell = |term: &Terminal<TestBackend>, r: ratatui::layout::Rect, dx: u16| {
            term.backend().buffer()[(r.x + dx, r.y)]
                .symbol()
                .to_string()
        };
        assert_eq!(cell(&term, rect(&h, "@tbed:icon:rocket"), 1), "🚀");
        assert_eq!(cell(&term, rect(&h, "@tbed:save"), 2), "S");
        click(&mut h, "@tbed:icon:rocket");
        let icon = |h: &Harness| match &h.app.overlay {
            Some(Overlay::ToolbarEditor { icon_input, .. }) => icon_input.clone(),
            _ => panic!("editor closed"),
        };
        assert_eq!(icon(&h), "🚀");
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL);
        h.app.handle_event(Event::Key(right));
        assert_eq!(icon(&h), "🐛");

        for (input, stored) in [("Branch", "⎇"), ("🧠", "🧠"), (">_", ">_")] {
            h.app
                .save_toolbar_editor(
                    Some("x".into()),
                    global,
                    "X".into(),
                    input.into(),
                    "true".into(),
                    Tone::Info,
                    false,
                    None,
                )
                .unwrap();
            assert_eq!(h.app.global_toolbar.last().unwrap().icon, [stored]);
        }
        h.app.shutdown_all().await;
    }

    /// A task whose agent (a silent `cat`) reports through hooks.
    async fn hooked_task(h: &mut Harness, title: &str) -> (String, String) {
        let id = create(h, command_task_spec(title, "cat", None)).await;
        let idx = h.app.resolve_task(&id).unwrap();
        h.app.tasks[idx].command = None;
        let tab = h.app.tasks[idx].tab_id.clone().unwrap();
        (id, tab)
    }

    async fn hook(h: &mut Harness, task: &str, event: &str, message: &str) {
        h.app
            .execute_command(AppCommand::HookEvent {
                task: Some(task.to_string()),
                tab: None,
                event: event.into(),
                message: Some(message.into()),
                payload: None,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn waiting_agents_notify_once_and_are_found_by_urgency() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let (a, tab_a) = hooked_task(&mut h, "A").await;
        let (b, tab_b) = hooked_task(&mut h, "B").await;
        h.app.window_focused = false;
        for task in [&a, &b] {
            hook(&mut h, task, "UserPromptSubmit", "").await;
        }
        h.app.on_tick();
        assert!(h.app.agents_working() && h.app.sent_alerts.is_empty());

        // The turn ended and started within one tick: still one notification.
        hook(&mut h, &a, "Stop", "All tests pass\nmore").await;
        h.app.on_tick();
        h.app.on_tick();
        assert_eq!(h.app.sent_alerts.len(), 1);
        assert_eq!(h.app.sent_alerts[0].title, "A is ready");
        assert!(h.app.sent_alerts[0].body.starts_with("All tests pass"));
        hook(&mut h, &b, "PermissionRequest", "run rm?").await;
        hook(&mut h, &b, "Notification", "run rm?").await;
        h.app.on_tick();
        assert_eq!(h.app.sent_alerts.len(), 2);
        assert_eq!(h.app.sent_alerts[1].title, "B needs you");
        assert!(!h.app.agents_working(), "waiting must not keep it awake");

        // Questions first, then results; looking at them clears results only.
        h.app.window_focused = true;
        for (tab, left) in [(&tab_b, 2), (&tab_a, 1)] {
            h.app.jump_to_waiting();
            assert_eq!(&h.app.tabs[h.app.active].id, tab);
            h.app.on_tick();
            assert_eq!(h.app.attention.len(), left);
        }
        // Answered: nobody waits any more.
        hook(&mut h, &b, "PostToolUse", "").await;
        assert!(h.app.next_waiting_tab().is_none());

        // With the window in front there is no notification outside of it.
        h.app.select_tab(0);
        hook(&mut h, &b, "Stop", "").await;
        h.app.on_tick();
        assert_eq!(h.app.sent_alerts.len(), 2);
        assert!(h.app.next_waiting_tab().is_some());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn helpers_of_a_live_lead_do_not_disturb_the_user() {
        let mut h = harness_with(fast_cfg(), std::env::temp_dir());
        let (lead, _) = hooked_task(&mut h, "Lead").await;
        let (child, _) = hooked_task(&mut h, "Child").await;
        let idx = h.app.resolve_task(&child).unwrap();
        h.app.tasks[idx].parent_id = Some(lead);
        h.app.window_focused = false;
        for event in ["UserPromptSubmit", "Stop"] {
            hook(&mut h, &child, event, "").await;
            h.app.on_tick();
        }
        assert!(h.app.sent_alerts.is_empty());
        hook(&mut h, &child, "PermissionRequest", "ok?").await;
        h.app.on_tick();
        assert_eq!(h.app.sent_alerts.len(), 1);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn new_worktrees_get_env_files_and_run_the_saved_setup_first() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        std::fs::write(repo.join(".git/info/exclude"), ".env\n").unwrap();
        std::fs::write(repo.join(".env"), "KEY=1").unwrap();
        h.app.projects.push(konsol_core::Project {
            id: "p".into(),
            name: "p".into(),
            path: repo.canonicalize().unwrap().to_string_lossy().into_owned(),
            last_opened_epoch_secs: 0,
            hidden: false,
            toolbar: Vec::new(),
            setup_command: Some("sleep 0.3; cp .env setup-ran".into()),
        });
        let agent = crate::config::AgentConfig {
            command: "/bin/cat".into(),
            runtime: RuntimeKind::Pty,
            ..Default::default()
        };
        h.app.cfg.agents.insert("cat".into(), agent);
        let spec = TaskSpec {
            title: "S".into(),
            agent: Some("cat".into()),
            prompt: Some("hello agent".into()),
            worktree: true,
            ..Default::default()
        };
        let id = create(&mut h, spec).await;
        let dir = worktree_dir(&h, &id);
        assert_eq!(std::fs::read_to_string(dir.join(".env")).unwrap(), "KEY=1");
        assert_eq!(h.app.setup_tabs.len(), 1);
        // The prompt waits for the setup and then reaches the agent.
        let mut sent = false;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            while let Ok(signal) = h._signal_rx.try_recv() {
                sent |= matches!(signal, AppSignal::SendPrompt { .. });
                assert!(dir.join("setup-ran").exists());
                h.app.handle_signal(signal);
            }
            if sent {
                break;
            }
        }
        let tab = task_of(&h, &id).tab_id.unwrap();
        let tab = h.app.resolve_tab(Some(&tab)).unwrap();
        assert!(
            sent,
            "{}",
            h.app.terminal_read_value(tab, true, 50).unwrap()
        );
        h.app.on_tick();
        assert!(h.app.setup_tabs.is_empty());
        h.app.shutdown_all().await;
    }

    fn press(app: &mut App, code: crossterm::event::KeyCode) {
        let key = crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        app.handle_event(crossterm::event::Event::Key(key));
    }

    #[test]
    fn settings_have_pages_that_keys_and_clicks_reach() {
        use crate::features::Feature;
        use crossterm::event::KeyCode;
        use konsol_ui::settings::{Page, SWITCHES, neighbor, page_of, rows};
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let mut h = harness();
        let pages = Feature::pages();
        // Every setting is on one page.
        let mut all: Vec<usize> = Page::ALL.iter().flat_map(|p| rows(*p, &pages)).collect();
        let order = all.clone();
        all.sort();
        assert_eq!(all, (0..=SWITCHES + Feature::ALL.len()).collect::<Vec<_>>());
        let chosen = |h: &Harness| match &h.app.overlay {
            Some(Overlay::Settings { selected, .. }) => *selected,
            other => panic!("{other:?}"),
        };
        h.app.open_settings();
        for _ in 0..60 {
            press(&mut h.app, KeyCode::Down);
        }
        assert_eq!(chosen(&h), *order.last().unwrap());
        for _ in 0..60 {
            press(&mut h.app, KeyCode::Up);
        }
        assert_eq!(chosen(&h), 0);
        press(&mut h.app, KeyCode::Tab);
        assert_eq!(page_of(chosen(&h), &pages), Page::Window);
        press(&mut h.app, KeyCode::Left);
        press(&mut h.app, KeyCode::Left);
        assert_eq!(page_of(chosen(&h), &pages), Page::Server);

        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let text = |t: &ratatui::Terminal<ratatui::backend::TestBackend>,
                    r: ratatui::layout::Rect| {
            (r.x..r.right())
                .map(|x| t.backend().buffer()[(x, r.y)].symbol())
                .collect::<String>()
        };
        let mut heights = Vec::new();
        for (p, page) in Page::ALL.iter().enumerate() {
            h.app.draw(&mut terminal).unwrap();
            let hits = h.app.hits.overlay_hits.clone();
            let find = |token: String| hits.iter().find(|(_, t)| *t == token).unwrap().0;
            let r = find(format!("@settings:page:{p}"));
            click(&mut h, r.x + 1, r.y);
            assert_eq!(page_of(chosen(&h), &pages), *page);
            h.app.draw(&mut terminal).unwrap();
            let screen = terminal.backend().buffer().clone();
            heights.push((0..24).filter(|y| screen[(0, *y)].symbol() == "╰").count());
            let hits = h.app.hits.overlay_hits.clone();
            assert_eq!(hits.len(), Page::ALL.len() + rows(*page, &pages).len());
            for (i, f) in Feature::ALL
                .iter()
                .enumerate()
                .filter(|(_, f)| f.page() == *page)
            {
                let token = format!("@settings:feature:{i}");
                let r = hits.iter().find(|(_, t)| *t == token).unwrap().0;
                let row = text(&terminal, r);
                assert!(row.contains(f.label()) && row.contains("● On"), "{row}");
                click(&mut h, r.x + 4, r.y);
                assert!(!h.app.cfg.features.get(*f));
                h.app.draw(&mut terminal).unwrap();
                assert!(text(&terminal, r).contains("○ Off"));
                press(&mut h.app, KeyCode::Char(' '));
                assert!(h.app.cfg.features.get(*f));
                h.app.draw(&mut terminal).unwrap();
                // Both meanings are explained in full.
                let all: String = (0..24)
                    .map(|y| text(&terminal, ratatui::layout::Rect::new(0, y, 80, 1)))
                    .collect();
                assert!(all.contains(f.describe(true)), "{all}");
                assert!(all.contains(f.describe(false)), "{all}");
            }
        }
        assert_eq!(neighbor(0, -1, &pages), 0);
        assert!(heights.windows(2).all(|w| w[0] == w[1]));
    }

    fn list_titles(h: &Harness) -> Vec<String> {
        match &h.app.overlay {
            Some(Overlay::Palette(p)) => p.visible().iter().map(|i| i.title.clone()).collect(),
            other => panic!("no list open: {other:?}"),
        }
    }

    async fn list_loaded(h: &mut Harness) {
        let done = run_until(
            h,
            5000,
            |h| matches!(&h.app.overlay, Some(Overlay::Palette(p)) if !p.loading),
        );
        assert!(done.await);
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn cat_agent() -> crate::config::AgentConfig {
        crate::config::AgentConfig {
            command: "/bin/cat".into(),
            runtime: RuntimeKind::Pty,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_turn_is_undone_from_the_list_but_not_under_a_working_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        h.app.cfg.agents.insert("cat".into(), cat_agent());
        let spec = TaskSpec {
            title: "T".into(),
            agent: Some("cat".into()),
            cwd: Some(repo.to_string_lossy().into_owned()),
            activate: Some(true),
            ..Default::default()
        };
        let created = h.app.execute_command(AppCommand::TaskCreate {
            spec,
            activate: true,
        });
        let id = created.await.unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        std::fs::write(repo.join("mine.txt"), "mine").unwrap();

        // The start of the turn is answered only after the snapshot.
        let (reply, answer) = tokio::sync::oneshot::channel();
        h.app
            .handle_envelope(konsol_core::CommandEnvelope {
                caller: konsol_core::CallerIdentity {
                    operator: true,
                    ..Default::default()
                },
                command: AppCommand::HookEvent {
                    task: Some(id.clone()),
                    tab: None,
                    event: "UserPromptSubmit".into(),
                    message: None,
                    payload: Some(json!({"prompt": "delete everything"})),
                },
                reply,
            })
            .await;
        answer.await.unwrap().unwrap();
        std::fs::remove_file(repo.join("mine.txt")).unwrap();
        std::fs::write(repo.join("agent.txt"), "x").unwrap();

        h.app.run_action(crate::extras::Action::Turns);
        list_loaded(&mut h).await;
        assert_eq!(list_titles(&h), ["Before: delete everything"]);
        press(&mut h.app, KeyCode::Enter);
        list_loaded(&mut h).await;
        assert_eq!(list_titles(&h)[0], "Go back: change 2 file(s)");
        press(&mut h.app, KeyCode::Enter);
        assert!(
            h.app
                .toasts
                .last()
                .unwrap()
                .message
                .contains("Stop it first")
        );
        assert!(repo.join("agent.txt").exists());

        hook(&mut h, &id, "Stop", "").await;
        h.app.run_action(crate::extras::Action::Turns);
        list_loaded(&mut h).await;
        type_text(&mut h.app, "everything before");
        press(&mut h.app, KeyCode::Enter);
        list_loaded(&mut h).await;
        press(&mut h.app, KeyCode::Enter);
        assert!(run_until(&mut h, 5000, |_| repo.join("mine.txt").exists()).await);
        assert!(!repo.join("agent.txt").exists());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn tabs_and_conversations_come_back_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            || crate::store::StateStore::with_orchestrations_dir(tmp.path(), &tmp.path().join("o"));
        let mut cfg = fast_cfg();
        // `cat` fails on the resume options, so use a program that waits.
        let mut agent = cat_agent();
        agent.command = "/bin/sh".into();
        agent.args = vec!["-c".into(), "sleep 30".into(), "agent".into()];
        agent.base = Some("claude".into());
        cfg.agents.insert("helper".into(), agent);
        let mut h = harness_with(cfg.clone(), std::env::temp_dir());
        h.app.attach_store(store());
        h.app.run_action(crate::extras::Action::Key('c'));
        let spec = TaskSpec {
            title: "Long work".into(),
            agent: Some("helper".into()),
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            ..Default::default()
        };
        let id = create(&mut h, spec).await;
        h.app
            .execute_command(AppCommand::HookEvent {
                task: Some(id.clone()),
                tab: None,
                event: "Stop".into(),
                message: None,
                payload: Some(json!({"session_id": "2611e4f8-e2b4"})),
            })
            .await
            .unwrap();
        h.app.persist_state_now(None, None);
        let count = h
            .app
            .tabs
            .iter()
            .filter(|t| t.terminal.agent.is_some())
            .count();
        h.app.shutdown_all().await;

        let mut h = harness_with(cfg, std::env::temp_dir());
        h.app.tabs.clear();
        h.app.attach_store(store());
        let saved = h.app.restore_persisted_state();
        assert_eq!(saved.len(), count);
        h.app.restore_tabs(saved);
        assert_eq!(h.app.tabs.len(), count);
        let task = task_of(&h, &id);
        assert_eq!(task.status, TaskStatus::Waiting);
        let tab = h
            .app
            .tabs
            .iter()
            .find(|t| Some(&t.id) == task.tab_id.as_ref());
        let tab = tab.unwrap();
        assert_eq!(
            tab.terminal.acp_session_id.as_deref(),
            Some("2611e4f8-e2b4")
        );
        h.app.window_focused = false;
        h.app.on_tick();
        assert!(h.app.sent_alerts.is_empty(), "restoring must not notify");
        // Nothing in the claimed file until the tick saved the new tabs.
        let saved = store().load_snapshot().unwrap().unwrap().open_tabs;
        assert_eq!(saved.len(), count);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn the_quit_dialog_asks_whether_tabs_open_again() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let tmp = tempfile::tempdir().unwrap();
        let store =
            || crate::store::StateStore::with_orchestrations_dir(tmp.path(), &tmp.path().join("o"));
        let reopen = |h: &Harness| match h.app.overlay {
            Some(Overlay::ConfirmQuit { reopen, .. }) => reopen,
            _ => panic!("no quit dialog"),
        };
        for keep in [true, false] {
            let mut h = harness_with(fast_cfg(), std::env::temp_dir());
            h.app.attach_store(store());
            h.app.run_action(crate::extras::Action::Key('c'));
            let count = h.app.saved_tabs().len();
            assert!(count > 0);

            h.app.request_quit();
            assert_eq!(reopen(&h), Some(true));
            press(&mut h.app, KeyCode::Char(' '));
            assert_eq!(reopen(&h), Some(false));
            if keep {
                press(&mut h.app, KeyCode::Char(' '));
            } else {
                // Cancel forgets the answer; then the same with the mouse.
                press(&mut h.app, KeyCode::Esc);
                assert!(!h.app.forget_tabs);
                h.app.request_quit();
                let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
                for token in ["@quit:reopen", "@quit:ok"] {
                    h.app.draw(&mut terminal).unwrap();
                    let hits = &h.app.hits.overlay_hits;
                    let (rect, _) = hits.iter().find(|(_, t)| t == token).unwrap();
                    let (x, y) = (rect.x, rect.y);
                    let row: String = (x..rect.right())
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect();
                    let label = if token == "@quit:ok" {
                        "OK"
                    } else {
                        "[x] Reopen"
                    };
                    assert!(row.contains(label), "{row}");
                    h.app
                        .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                            kind: crossterm::event::MouseEventKind::Down(
                                crossterm::event::MouseButton::Left,
                            ),
                            column: x + 1,
                            row: y,
                            modifiers: KeyModifiers::NONE,
                        }));
                }
            }
            if keep {
                press(&mut h.app, KeyCode::Enter);
            }
            assert!(h.app.should_quit);
            h.app.persist_state_now(Some("shutdown"), None);
            h.app.shutdown_all().await;
            let saved = store().load_snapshot().unwrap().unwrap().open_tabs;
            assert_eq!(saved.len(), if keep { count } else { 0 });
        }

        // Nothing to ask when tabs never open again.
        let mut cfg = fast_cfg();
        cfg.features.restore_tabs = false;
        let mut h = harness_with(cfg, std::env::temp_dir());
        h.app.attach_store(store());
        h.app.request_quit();
        assert_eq!(reopen(&h), None);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn profiles_get_their_own_folder_and_take_over_used_up_plans() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = fast_cfg();
        let mut claude = cat_agent();
        claude.command = "/bin/sh".into();
        claude.args = vec!["-c".into(), "echo dir=$CLAUDE_CONFIG_DIR; sleep 30".into()];
        cfg.agents.insert("claude".into(), claude);
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        h.app.run_action(crate::extras::Action::ProfileForm);
        let dir = tmp.path().join("work account");
        for text in ["work", "", dir.to_str().unwrap(), "claude"] {
            type_text(&mut h.app, text);
            press(&mut h.app, KeyCode::Enter);
        }
        press(&mut h.app, KeyCode::Enter);
        assert!(dir.is_dir(), "{:?}", h.app.overlay);
        h.app.overlay = None;
        let text = toml::to_string_pretty(&h.app.cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.agents["work"].base.as_deref(), Some("claude"));
        assert_eq!(h.app.with_fallback("claude"), "claude");

        let window = |label: &str, reset: i64| crate::usage::UsageWindow {
            label: label.into(),
            used_percent: 100.0,
            reset_at: Some(chrono::Utc::now().timestamp() + reset),
            detail: None,
        };
        let mut usage = crate::usage::AgentUsage {
            id: "claude".into(),
            windows: vec![window("Weekly · Opus", 60), window("5-hour", -60)],
            ..Default::default()
        };
        h.app.usage_snapshot.agents = vec![usage.clone()];
        assert_eq!(h.app.with_fallback("claude"), "claude");
        usage.windows.push(window("Weekly", 3600));
        h.app.usage_snapshot.agents = vec![usage];
        let spec = TaskSpec {
            title: "T".into(),
            agent: Some("claude".into()),
            ..Default::default()
        };
        let id = create(&mut h, spec).await;
        let task = task_of(&h, &id);
        assert_eq!(task.agent.as_deref(), Some("work"));
        let tab = h.app.resolve_tab(task.tab_id.as_deref()).unwrap();
        let want = format!("dir={}", dir.display());
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(run_until(&mut h, 5000, |h| read(h).contains(&want)).await);
        // Two used-up agents that name each other end the search.
        h.app.cfg.agents.get_mut("work").unwrap().fallback = Some("claude".into());
        assert_eq!(h.app.with_fallback("claude"), "work");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn due_schedules_start_once_even_with_two_instances() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("schedules.json");
        let mut cfg = fast_cfg();
        cfg.agents.insert("cat".into(), cat_agent());
        let mut a = harness_with(cfg.clone(), tmp.path().to_path_buf());
        let mut b = harness_with(cfg, tmp.path().to_path_buf());
        a.app.load_schedules(path.clone());
        a.app.run_action(crate::extras::Action::ScheduleForm);
        for (i, text) in ["Nightly", "", "", "say hi", ""].into_iter().enumerate() {
            if i == 1 {
                for _ in 0..20 {
                    press(&mut a.app, KeyCode::Backspace);
                }
                type_text(&mut a.app, "cat");
            }
            type_text(&mut a.app, text);
            press(&mut a.app, KeyCode::Enter);
        }
        press(&mut a.app, KeyCode::Enter);
        assert_eq!(a.app.schedules.len(), 1, "{:?}", a.app.overlay);
        let due = chrono::Local::now().timestamp() - 60;
        crate::schedules::update(&path, |list| list[0].next_run = Some(due)).unwrap();
        a.app.load_schedules(path.clone());
        b.app.load_schedules(path.clone());
        for h in [&mut a, &mut b] {
            h.app.schedules_checked -= Duration::from_secs(60);
            h.app.on_tick();
            h.app.drain_pending().await;
        }
        assert_eq!((a.app.tasks.len(), b.app.tasks.len()), (1, 0));
        assert!(a.app.tasks[0].title.starts_with("Nightly · "));
        assert_eq!(b.app.schedules[0].history.len(), 1);
        assert!(b.app.schedules[0].next_run.unwrap() > due + 60);
        a.app.shutdown_all().await;
        b.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn failed_checks_go_to_the_agent_of_the_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        crate::github::tests::fake_gh(
            &repo,
            r#"case "$1" in
pr) echo '[{"number":7,"title":"Seven","headRefName":"konsol/w","url":"https://x/7","statusCheckRollup":[{"conclusion":"FAILURE","detailsUrl":"https://x/actions/runs/5/job/1"}]}]';;
run) echo 'assertion failed: 1 == 2';;
esac"#,
        );
        h.app.cwd = repo.clone();
        h.app.tabs[0].workspace = repo.clone();
        h.app.cfg.agents.insert("cat".into(), cat_agent());
        let spec = TaskSpec {
            title: "W".into(),
            agent: Some("cat".into()),
            worktree: true,
            ..Default::default()
        };
        let id = create(&mut h, spec).await;
        h.app.select_tab(0);
        h.app.run_action(crate::extras::Action::Pulls);
        list_loaded(&mut h).await;
        assert_eq!(list_titles(&h), ["#7 Seven"]);
        press(&mut h.app, KeyCode::Enter);
        assert_eq!(list_titles(&h).len(), 2);
        press(&mut h.app, KeyCode::Enter);
        let tab = task_of(&h, &id).tab_id.unwrap();
        let tab = h.app.resolve_tab(Some(&tab)).unwrap();
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(run_until(&mut h, 8000, |h| read(h).contains("assertion failed")).await);
        h.app.shutdown_all().await;
    }

    #[test]
    fn lists_and_forms_fit_small_screens_and_are_clickable() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let mut h = harness();
        for (w, height) in [(120, 40), (60, 12), (20, 5), (1, 1)] {
            let backend = ratatui::backend::TestBackend::new(w, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            for key in ['f', 'g', 's', 'e', 'u'] {
                h.app.run_prefix_command(key);
                h.app.draw(&mut terminal).unwrap();
            }
            h.app.run_action(crate::extras::Action::ProfileForm);
            h.app.draw(&mut terminal).unwrap();
        }
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let cell = |t: &str, h: &Harness| {
            let hit = h.app.hits.overlay_hits.iter().find(|(_, x)| x == t);
            hit.unwrap().0
        };
        for (token, text) in [("@form:submit", " Create "), ("@form:cancel", " Cancel ")] {
            let r = cell(token, &h);
            let shown: String = (r.x..r.right())
                .map(|x| terminal.backend().buffer()[(x, r.y)].symbol())
                .collect();
            assert_eq!(shown, text);
        }
        h.app.palette_click("@form:cancel");
        h.app.open_profiles();
        h.app.draw(&mut terminal).unwrap();
        let r = cell("@palette:0", &h);
        let shown: String = (r.x..r.right())
            .map(|x| terminal.backend().buffer()[(x, r.y)].symbol())
            .collect();
        assert!(shown.contains("New profile"), "{shown}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agents_run_on_after_a_crash_with_their_tab_queue_and_token() {
        let tmp = tempfile::tempdir().unwrap();
        let store =
            || crate::store::StateStore::with_orchestrations_dir(tmp.path(), &tmp.path().join("o"));
        let start = || {
            let mut cfg = fast_cfg();
            cfg.agents.insert("cat".into(), cat_agent());
            let mut h = harness_with(cfg, tmp.path().to_path_buf());
            h.app.mcp_url = Some("http://127.0.0.1:1/mcp".into());
            h.app.attach_store(store());
            h
        };
        let mut h = start();
        h.app.keeper = Some(crate::kept::tests::keeper(tmp.path()));
        let id = create(
            &mut h,
            TaskSpec {
                title: "Long work".into(),
                agent: Some("cat".into()),
                ..Default::default()
            },
        )
        .await;
        let task = task_of(&h, &id);
        let tab = h.app.resolve_tab(task.tab_id.as_deref()).unwrap();
        let read = |h: &Harness, tab: usize| {
            h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string()
        };
        h.app.write_terminal(tab, "before the crash", true).unwrap();
        assert!(run_until(&mut h, 5000, |h| read(h, tab).contains("before the crash")).await);
        let (tab_id, pid) = {
            let tab = &h.app.tabs[tab];
            let handle = tab.terminal.handle.as_ref().unwrap();
            assert!(handle.kept_name().is_some());
            (tab.id.clone(), handle.pid())
        };
        let token = h.app.task_tokens[&id].clone();
        let i = h.app.resolve_task(&id).unwrap();
        h.app.tasks[i].queue.push("still to do".into());
        let status = h.app.tasks[i].status;
        h.app.persist_state_now(None, None);
        for tab in &h.app.tabs {
            if let Some(handle) = &tab.terminal.handle {
                handle.disconnect();
            }
        }

        let mut h2 = start();
        for tab in std::mem::take(&mut h2.app.tabs) {
            tab.terminal.handle.unwrap().kill();
        }
        h2.app.keeper = Some(crate::kept::tests::keeper(tmp.path()));
        let saved = h2.app.restore_persisted_state();
        h2.app.restore_tabs(saved);
        let task = task_of(&h2, &id);
        assert_eq!(task.tab_id.as_deref(), Some(tab_id.as_str()));
        assert_eq!((task.status, task.queue.len()), (status, 1));
        assert!(!status.is_terminal() && task.note.is_none());
        assert_eq!(h2.app.task_tokens[&id], token);
        let tab = h2.app.resolve_tab(Some(&tab_id)).unwrap();
        assert_eq!(
            h2.app.tabs[tab].terminal.handle.as_ref().unwrap().pid(),
            pid
        );
        assert!(run_until(&mut h2, 5000, |h| read(h, tab).contains("before the crash")).await);
        // The queue is delivered to the same program.
        assert!(run_until(&mut h2, 5000, |h| read(h, tab).contains("still to do")).await);
        let next = h2.app.next_id("tab");
        assert!(!h2.app.tabs.iter().any(|t| t.id == next));

        h2.app.close_tab(tab).unwrap();
        h2.app.shutdown_all().await;
        let gone = run_until(&mut h2, 5000, |h| h.app.kept_terminals().is_empty());
        assert!(gone.await, "{:?}", h2.app.kept_terminals());
        h.app.tabs.clear();
    }

    #[tokio::test]
    async fn waiting_prompts_are_listed_sent_early_or_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = fast_cfg();
        cfg.queue_idle_ms = 600_000;
        cfg.agents.insert("cat".into(), cat_agent());
        let mut h = harness_with(cfg, tmp.path().to_path_buf());
        let id = create(
            &mut h,
            TaskSpec {
                title: "Busy".into(),
                agent: Some("cat".into()),
                activate: Some(true),
                ..Default::default()
            },
        )
        .await;
        let tab = h
            .app
            .resolve_tab(task_of(&h, &id).tab_id.as_deref())
            .unwrap();
        h.app.active = tab;
        for text in ["first one", "second one", "third one"] {
            h.app
                .cmd_task_send(&id, text.into(), true, SendMode::Queue)
                .unwrap();
        }
        assert_eq!(h.app.waiting_here(), 3);
        h.app.run_prefix_command('i');
        assert_eq!(list_titles(&h), ["first one", "second one", "third one"]);
        press(&mut h.app, KeyCode::Down);
        press(&mut h.app, KeyCode::Enter);
        press(&mut h.app, KeyCode::Enter);
        assert_eq!(task_of(&h, &id).queue, ["first one", "third one"]);
        let tab = h
            .app
            .resolve_tab(task_of(&h, &id).tab_id.as_deref())
            .unwrap();
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(run_until(&mut h, 5000, |h| read(h).contains("second one")).await);

        h.app.run_prefix_command('i');
        press(&mut h.app, KeyCode::Enter);
        press(&mut h.app, KeyCode::Down);
        press(&mut h.app, KeyCode::Enter);
        assert_eq!(task_of(&h, &id).queue, ["third one"]);
        assert_eq!(list_titles(&h), ["third one"]);
        assert!(!read(&h).contains("first one"));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn finished_worktrees_go_together_and_unmerged_work_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        let mut dirs = Vec::new();
        for name in ["plain", "gone", "dirty", "ahead", "forgotten", "used"] {
            let made = h
                .app
                .create_worktree_impl(&repo, name, None, None, false)
                .await
                .unwrap();
            dirs.push(PathBuf::from(made.path));
        }
        std::fs::remove_dir_all(&dirs[1]).unwrap();
        std::fs::write(dirs[2].join("new.txt"), "x").unwrap();
        git(&dirs[3], &["commit", "--allow-empty", "-qm", "only here"]);
        h.app.worktrees.retain(|w| w.name != "forgotten");
        h.app.shell_in(dirs[5].to_str().unwrap());

        h.app.run_prefix_command('W');
        list_loaded(&mut h).await;
        let list: Vec<(String, String)> = match &h.app.overlay {
            Some(Overlay::Palette(p)) => p
                .items
                .iter()
                .map(|i| (i.title.clone(), i.detail.clone()))
                .collect(),
            _ => unreachable!(),
        };
        let state = |name: &str| list.iter().find(|i| i.0 == name).unwrap().1.clone();
        assert_eq!(list[0].0, "Remove all 3 finished worktrees", "{list:?}");
        assert!(state("dirty").contains("1 uncommitted"));
        assert!(state("ahead").contains("1 commit(s) not merged"));
        assert!(state("used").contains("used by tab"));
        assert!(state("gone").contains("folder is gone"));
        press(&mut h.app, KeyCode::Enter);
        h.app.drain_pending().await;
        let left: Vec<bool> = dirs.iter().map(|d| d.exists()).collect();
        assert_eq!(left, [false, false, true, true, false, true]);
        assert_eq!(h.app.worktrees.len(), 3);

        // Removing one with commits keeps its branch.
        h.app.run_prefix_command('W');
        list_loaded(&mut h).await;
        type_text(&mut h.app, "ahead");
        press(&mut h.app, KeyCode::Enter);
        press(&mut h.app, KeyCode::Enter);
        h.app.drain_pending().await;
        assert!(!dirs[3].exists());
        git(&repo, &["rev-parse", "--verify", "konsol/ahead"]);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn squash_merged_branches_are_finished_until_they_get_new_work() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let made = h.app.create_worktree_impl(&repo, "sq", None, None, false);
        let made = made.await.unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
            let out = std::process::Command::new("git")
                .args(id)
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let dir = Path::new(&made.path);
        std::fs::write(dir.join("work.txt"), "work").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "work"]);
        git(&repo, &["merge", "--squash", "-q", &made.branch]);
        git(&repo, &["commit", "-qm", "squashed"]);
        let merged = git(&repo, &["rev-parse", "HEAD"]);
        assert_eq!(worktree::own_commits(&repo, &made.branch).await, Some(1));
        assert!(worktree::work_is_in(&repo, &made.branch, &merged).await);
        std::fs::write(dir.join("more.txt"), "more").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-qm", "more"]);
        assert!(!worktree::work_is_in(&repo, &made.branch, &merged).await);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn project_variables_reach_its_programs_and_nobody_else() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let file = tmp.path().join("project-env.json");
        h.app.load_project_env(file.clone());
        h.app.projects.push(konsol_core::Project {
            id: "p1".into(),
            name: "Repo".into(),
            path: repo.canonicalize().unwrap().to_string_lossy().into_owned(),
            last_opened_epoch_secs: 0,
            hidden: false,
            toolbar: Vec::new(),
            setup_command: None,
        });
        h.app
            .run_action(crate::extras::Action::EnvForm("p1".into(), String::new()));
        type_text(&mut h.app, "KONSOL_X");
        press(&mut h.app, KeyCode::Enter);
        type_text(&mut h.app, "s3cret value");
        press(&mut h.app, KeyCode::Enter);
        press(&mut h.app, KeyCode::Enter);
        assert!(h.app.project_env.is_empty(), "reserved name");
        h.app.overlay = None;
        h.app
            .run_action(crate::extras::Action::EnvForm("p1".into(), String::new()));
        type_text(&mut h.app, "MY_KEY");
        press(&mut h.app, KeyCode::Enter);
        type_text(&mut h.app, "s3cret value");
        press(&mut h.app, KeyCode::Enter);
        press(&mut h.app, KeyCode::Enter);
        assert_eq!(h.app.project_env["p1"]["MY_KEY"], "s3cret value");
        assert!(!format!("{:?}", h.app.overlay).contains("s3cret"));
        let snapshot = h.app.execute_command(AppCommand::Snapshot).await.unwrap();
        assert!(!snapshot.to_string().contains("s3cret"));
        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&file).unwrap().permissions();
            assert_eq!(
                std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
                0o600
            );
        }

        let command = "echo key=[$MY_KEY]; sleep 20";
        let made = h.app.create_worktree_impl(&repo, "w", None, None, false);
        let worktree = made.await.unwrap().path;
        let outside = tmp.path().to_string_lossy().into_owned();
        let inside = repo.to_string_lossy().into_owned();
        for (dir, want) in [
            (inside, "key=[s3cret value]"),
            (worktree, "key=[s3cret value]"),
            (outside, "key=[]"),
        ] {
            let spec = TabSpec {
                command: Some(command.into()),
                cwd: Some(dir),
                title: None,
                agent: None,
            };
            let launch = h.app.resolve_launch(&spec).unwrap();
            let (tab, _) = h.app.create_tab(launch, true, None).unwrap();
            let read =
                |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
            assert!(
                run_until(&mut h, 5000, |h| read(h).contains(want)).await,
                "{want}"
            );
        }

        // A damaged file is left as it is.
        std::fs::write(&file, "{oops").unwrap();
        h.app.project_env_path = None;
        h.app.load_project_env(file.clone());
        assert!(h.app.project_env_path.is_none());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn history_is_searched_and_links_open() {
        let mut h = harness();
        let spec = TabSpec {
            command: Some(
                "seq -f 'row %g' 300; echo see https://example.org/a_b.; sleep 20".into(),
            ),
            title: None,
            agent: None,
            cwd: None,
        };
        let launch = h.app.resolve_launch(&spec).unwrap();
        let (tab, _) = h.app.create_tab(launch, true, None).unwrap();
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(
            run_until(&mut h, 5000, |h| read(h).contains("example.org")).await,
            "{}",
            read(&h)
        );
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        h.app.draw(&mut terminal).unwrap();
        h.app.focus = konsol_core::Focus::Center;
        h.app.run_prefix_command('/');
        type_text(&mut h.app, "row 12");
        h.app.draw(&mut terminal).unwrap();
        // 12 and 120 to 129; the newest first.
        assert!(h.app.find_hint().unwrap().contains(" 11/11"));
        let highlighted = |h: &App, t: &ratatui::Terminal<ratatui::backend::TestBackend>| {
            let inner = h.hits.center_inner.unwrap();
            let (buf, accent) = (t.backend().buffer(), h.theme.accent);
            let mut text = String::new();
            for y in inner.y..inner.bottom() {
                for x in inner.x..inner.right() {
                    if buf[(x, y)].bg == accent {
                        text.push_str(buf[(x, y)].symbol());
                        if buf[(x + 1, y)].bg != accent {
                            text.push_str(buf[(x + 1, y)].symbol());
                        }
                    }
                }
            }
            text
        };
        assert_eq!(highlighted(&h.app, &terminal), "row 129");
        for _ in 0..10 {
            press(&mut h.app, KeyCode::Up);
        }
        h.app.draw(&mut terminal).unwrap();
        assert!(h.app.find_hint().unwrap().contains(" 1/11"));
        assert_eq!(highlighted(&h.app, &terminal), "row 12 ");
        press(&mut h.app, KeyCode::Down);
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(highlighted(&h.app, &terminal), "row 120");
        press(&mut h.app, KeyCode::Esc);
        assert!(h.app.find_hint().is_none());

        h.app.tabs[tab].scrollback = 0;
        h.app.tabs[tab]
            .terminal
            .handle
            .as_ref()
            .unwrap()
            .set_scrollback(0);
        h.app.draw(&mut terminal).unwrap();
        let y = h
            .app
            .hits
            .center_lines
            .iter()
            .position(|l| l.contains("example.org"));
        let inner = h.app.hits.center_inner.unwrap();
        h.app
            .handle_event(Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: inner.x + 10,
                row: inner.y + y.unwrap() as u16,
                modifiers: KeyModifiers::CONTROL,
            }));
        let shown = |t: &crate::app::Toast| t.message.ends_with("https://example.org/a_b");
        assert!(
            h.app.toasts.iter().any(shown),
            "{:?}",
            h.app.toasts.last().map(|t| &t.message)
        );
        h.app.run_prefix_command('k');
        assert_eq!(list_titles(&h), ["https://example.org/a_b"]);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn colors_are_picked_saved_previewed_and_reset() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::style::Color;
        let mut h = harness();
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let original = h.app.theme.clone();
        let mouse = |h: &mut Harness, kind, column, row| {
            let modifiers = KeyModifiers::NONE;
            h.app.handle_event(Event::Mouse(MouseEvent {
                kind,
                column,
                row,
                modifiers,
            }));
        };
        let down = MouseEventKind::Down(MouseButton::Left);
        let rect = |h: &Harness, token: &str| {
            let hits = &h.app.hits.overlay_hits;
            hits.iter()
                .find(|(_, t)| t == token)
                .unwrap_or_else(|| panic!("{token}: {hits:?}"))
                .0
        };
        h.app.open_settings();
        h.app.draw(&mut terminal).unwrap();
        let r = rect(&h, "@settings:bg-color");
        mouse(&mut h, down, r.x + 3, r.y);
        h.app.draw(&mut terminal).unwrap();
        // Full saturation at the right edge, held and dragged beyond the field.
        let field = rect(&h, "@color:field");
        mouse(&mut h, down, field.x + 4, field.y + 4);
        mouse(&mut h, MouseEventKind::Drag(MouseButton::Left), 119, 0);
        mouse(&mut h, MouseEventKind::Up(MouseButton::Left), 119, 0);
        mouse(
            &mut h,
            MouseEventKind::Drag(MouseButton::Left),
            field.x,
            field.y + 9,
        );
        let hue = rect(&h, "@color:hue");
        mouse(&mut h, down, hue.x, hue.y);
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(h.app.theme.bg, Color::Rgb(255, 0, 0), "preview");
        assert_eq!(h.app.cfg.ui.bg_color, "#0D1017", "not saved yet");
        press(&mut h.app, KeyCode::Char('s'));
        type_text(&mut h.app, "#123456");
        press(&mut h.app, KeyCode::Char('s'));
        assert_eq!(h.app.cfg.ui.custom_colors, ["#123456", "#FF0000"]);
        h.app.draw(&mut terminal).unwrap();
        let mine = rect(&h, "@color:custom:1");
        mouse(&mut h, down, mine.x, mine.y);
        press(&mut h.app, KeyCode::Enter);
        assert_eq!(h.app.cfg.ui.bg_color, "#FF0000");
        assert!(matches!(h.app.overlay, Some(Overlay::Settings { .. })));

        // An agent gets a color of its own, which survives saving.
        let orch = h.app.create_orchestration("Colors".into(), None);
        h.app.add_agent_to_orchestration(&orch, "claude").unwrap();
        let agent = h.app.orchestrations[0].agents[0].id.clone();
        h.app.open_orch_color_picker(&orch, &agent);
        for _ in 0..20 {
            press(&mut h.app, KeyCode::Down);
        }
        press(&mut h.app, KeyCode::Enter);
        type_text(&mut h.app, "ABCDEF");
        press(&mut h.app, KeyCode::Enter);
        let want = konsol_core::AgentColor::Custom(0xAB, 0xCD, 0xEF);
        assert_eq!(h.app.orchestrations[0].agents[0].color, want);
        let text = serde_json::to_string(&want).unwrap();
        assert_eq!(
            serde_json::from_str::<konsol_core::AgentColor>(&text).unwrap(),
            want
        );

        h.app.open_settings();
        h.app.draw(&mut terminal).unwrap();
        let r = rect(&h, "@settings:reset-theme");
        mouse(&mut h, down, r.x + 3, r.y);
        assert_eq!(h.app.cfg.ui.bg_color, "#FF0000", "asks first");
        press(&mut h.app, KeyCode::Enter);
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(h.app.theme.bg, original.bg);
        assert_eq!(h.app.theme.accent, original.accent);
        assert_eq!(h.app.cfg.ui.custom_colors.len(), 2);
        assert_eq!(h.app.orchestrations[0].agents[0].color, want);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn dialogs_darken_the_screen_behind_them_only_while_open() {
        use ratatui::style::Color;
        let mut h = harness();
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let plain = terminal.backend().buffer().clone();
        let Color::Rgb(r, g, b) = plain[(0, 0)].bg else {
            panic!("{:?}", plain[(0, 0)]);
        };
        let part = |v: u8| (u16::from(v) * 45 / 100) as u8;
        let dark = Color::Rgb(part(r), part(g), part(b));
        h.app.open_settings();
        h.app.draw(&mut terminal).unwrap();
        // Drawing again must not darken it further.
        h.app.draw(&mut terminal).unwrap();
        let shown = terminal.backend().buffer();
        assert_eq!(shown[(0, 0)].bg, dark);
        assert_eq!(shown[(0, 0)].symbol(), plain[(0, 0)].symbol());
        assert_eq!(shown[(60, 20)].bg, h.app.theme.surface, "the dialog itself");
        assert_eq!(shown[(0, 39)].bg, plain[(0, 39)].bg, "its keys");
        h.app
            .pick_color(crate::color_picker::ColorTarget::Navigation);
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 0)].bg, plain[(0, 0)].bg);
        h.app.overlay = None;
        h.app.draw(&mut terminal).unwrap();
        assert_eq!(terminal.backend().buffer()[(0, 0)], plain[(0, 0)]);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn run_buttons_open_a_shell_in_the_list_of_their_project() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let project = h.app.ensure_project_for_path(&repo, true);
        h.app.apply_toolbar_scope(Some(project.clone()));
        let command = "echo in=$(basename $PWD); sleep 30".to_string();
        h.app
            .save_toolbar_editor(
                None,
                ToolbarScope::Project,
                "Run".into(),
                "▶".into(),
                command,
                Tone::Accent,
                false,
                None,
            )
            .unwrap();
        let id = h.app.projects[0].toolbar[0].id.clone();
        let before = h.app.tabs.len();
        h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
        let tab = h.app.active;
        assert_eq!(h.app.tabs.len(), before + 1);
        assert!(h.app.tasks.is_empty(), "a shell, not a task");
        assert_eq!(h.app.tabs[tab].title, "Run");
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(run_until(&mut h, 5000, |h| read(h).contains("in=repo")).await);

        // Pressed again it stops the run and starts it in the same shell, from
        // the folder of the project.
        let runs = |h: &Harness| read(h).matches("in=repo").count();
        let pid = |h: &Harness| h.app.tabs[tab].terminal.handle.as_ref().unwrap().pid();
        let shell = pid(&h);
        for n in 2..4 {
            h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
            // The command is also echoed, but without its result.
            assert!(
                run_until(&mut h, 8000, |h| runs(h) == n).await,
                "{}",
                read(&h)
            );
        }
        assert_eq!((h.app.tabs.len(), pid(&h)), (before + 1, shell));

        // Ctrl+C ends the command and leaves a working shell.
        h.app.write_terminal(tab, "\u{3}", false).unwrap();
        h.app
            .write_terminal(tab, "cd / && echo still-$((40+2))", true)
            .unwrap();
        assert!(run_until(&mut h, 5000, |h| read(h).contains("still-42")).await);
        h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
        assert!(
            run_until(&mut h, 8000, |h| runs(h) == 4).await,
            "{}",
            read(&h)
        );

        // Something else the user started there is left alone.
        h.app.write_terminal(tab, "\u{3}", false).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.app
            .write_terminal(tab, "sleep 31; echo mine-$((1+1))", true)
            .unwrap();
        assert!(
            run_until(&mut h, 5000, |h| {
                let handle = h.app.tabs[tab].terminal.handle.as_ref().unwrap();
                handle.foreground_program().is_some()
            })
            .await
        );
        h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
        let told = |h: &Harness| {
            h.app
                .toasts
                .iter()
                .any(|t| t.message.contains("busy with another"))
        };
        assert!(run_until(&mut h, 3000, told).await);
        assert!(!read(&h).contains("mine-2") && runs(&h) == 4);

        let rows = |h: &mut Harness| {
            let backend = ratatui::backend::TestBackend::new(110, 34);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            h.app.draw(&mut terminal).unwrap();
            let buffer = terminal.backend().buffer().clone();
            let row = |y| (0..26).map(|x| buffer[(x, y)].symbol()).collect::<String>();
            (0..34).map(row).collect::<Vec<String>>()
        };
        let shown = rows(&mut h);
        let at = |text: &str| {
            let found = shown.iter().position(|r| r.contains(text));
            found.unwrap_or_else(|| panic!("{text}: {shown:#?}"))
        };
        assert!(at("▍ General") < at("▍ Projects"));
        assert!(at("▍ Projects") < at("    Shells"));
        assert_eq!(at("      ▸ Run"), at("    Shells") + 1);
        assert_eq!(at("      + New shell"), at("    Shells") + 2);

        // The row below opens another one there.
        h.app
            .activate_ui_action(&format!("@project-shell:{project}"));
        assert_eq!(h.app.tabs[h.app.active].project, Some(project.clone()));
        // So does Ctrl+B c on the project's own screen, but not the top row.
        h.app.select_project(&project);
        h.app.run_prefix_command('c');
        assert_eq!(h.app.tabs[h.app.active].project, Some(project.clone()));
        h.app.activate_ui_action("@new-shell");
        h.app.drain_pending().await;
        assert_eq!(h.app.tabs[h.app.active].project, None);
        let saved = h.app.saved_tabs();
        assert_eq!(saved.iter().filter(|t| t.project.is_some()).count(), 3);

        // Without its project a shell is still listed.
        h.app.projects.clear();
        let shown = rows(&mut h);
        assert!(shown.iter().any(|r| r.contains("  ● Run")), "{shown:#?}");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn frames_have_no_rgb_colors_for_terminals_without_them() {
        use ratatui::style::Color;
        let mut h = harness();
        let backend = ratatui::backend::TestBackend::new(110, 34);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let rgb = |t: &ratatui::Terminal<ratatui::backend::TestBackend>| {
            let cells = &t.backend().buffer().content;
            let is = |c: Color| matches!(c, Color::Rgb(..));
            cells.iter().filter(|c| is(c.fg) || is(c.bg)).count()
        };
        h.app.draw(&mut terminal).unwrap();
        assert!(rgb(&terminal) > 0);
        for value in ["256", "16"] {
            h.app.set_color_depth(value);
            h.app.draw(&mut terminal).unwrap();
            assert_eq!(rgb(&terminal), 0, "{value}");
            h.app.overlay = None;
            h.app.draw(&mut terminal).unwrap();
            assert_eq!(rgb(&terminal), 0, "{value}");
        }
        h.app.shutdown_all().await;
    }

    /// Draws the app and returns its rows.
    fn screen(h: &mut Harness) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(120, 36);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        // Twice, because the first frame tells how large the text is.
        h.app.draw(&mut terminal).unwrap();
        h.app.draw(&mut terminal).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row = |y| (0..120).map(|x| buffer[(x, y)].symbol()).collect();
        (0..36).map(row).collect()
    }

    fn press_key(h: &mut Harness, code: KeyCode, modifiers: KeyModifiers) {
        h.app.handle_event(crossterm::event::Event::Key(
            crossterm::event::KeyEvent::new(code, modifiers),
        ));
    }

    fn ctrl(h: &mut Harness, c: char) {
        press_key(h, KeyCode::Char(c), KeyModifiers::CONTROL);
    }

    fn enter(h: &mut Harness, text: &str) {
        for c in text.chars() {
            press_key(h, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    /// Choose a setting, which also opens its page.
    fn choose_setting(h: &mut Harness, row: usize) {
        match h.app.overlay.as_mut() {
            Some(Overlay::Settings { selected, .. }) => *selected = row,
            other => panic!("settings are not open: {other:?}"),
        }
    }

    fn mouse(h: &mut Harness, kind: crossterm::event::MouseEventKind, x: u16, y: u16) {
        h.app.handle_event(crossterm::event::Event::Mouse(
            crossterm::event::MouseEvent {
                kind,
                column: x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
        ));
    }

    fn click(h: &mut Harness, x: u16, y: u16) {
        use crossterm::event::{
            MouseButton::Left,
            MouseEventKind::{Down, Up},
        };
        mouse(h, Down(Left), x, y);
        mouse(h, Up(Left), x, y);
    }

    #[tokio::test]
    async fn the_files_list_opens_the_editor_that_saves() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let repo = std::fs::canonicalize(repo).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        std::fs::write(
            repo.join("src/main.rs"),
            "fn main() {\r\n    one();\r\n}\r\n",
        )
        .unwrap();
        std::fs::write(repo.join("picture.png"), [0u8, 1, 2]).unwrap();
        let project = h.app.ensure_project_for_path(&repo, true);
        let row = |h: &mut Harness, text: &str| {
            screen(h)
                .iter()
                .position(|r| r.chars().take(26).collect::<String>().contains(text))
        };

        // The list is folded first; hidden files are asked for.
        let header = row(&mut h, "▸ Files").unwrap() as u16;
        assert_eq!(row(&mut h, "base.txt"), None);
        click(&mut h, 4, header);
        assert!(row(&mut h, "▾ Files").is_some());
        assert!(row(&mut h, "base.txt") > row(&mut h, "▸ src"));
        assert_eq!(row(&mut h, ".git"), None);
        let hidden = row(&mut h, "Hidden files").unwrap() as u16;
        click(&mut h, 6, hidden);
        assert!(row(&mut h, ".git").is_some());
        click(&mut h, 6, hidden);
        let src = row(&mut h, "▸ src").unwrap() as u16;
        click(&mut h, 8, src);
        assert!(row(&mut h, "▸ deep").is_some());
        let main = row(&mut h, "main.rs").unwrap() as u16;
        click(&mut h, 10, main);
        assert!(h.app.editor_in_front());
        let shown = screen(&mut h);
        assert!(shown.iter().any(|r| r.contains("one();")), "{shown:#?}");
        assert!(
            shown.iter().any(|r| r.contains("CRLF · Rust")),
            "{shown:#?}"
        );

        // Type at a clicked place, with undo.
        let text = h.app.hits.editor_text.unwrap();
        click(&mut h, text.x + 7, text.y + 1);
        enter(&mut h, "X");
        let line = |h: &mut Harness| h.app.editor.current().unwrap().doc.lines()[1].clone();
        assert_eq!(line(&mut h), "    oneX();");
        ctrl(&mut h, 'z');
        assert_eq!(line(&mut h), "    one();");
        ctrl(&mut h, 'y');
        assert_eq!(h.app.editor.unsaved(), 1);

        // Drag over a word, cut it and paste it twice.
        let (left, y) = (MouseButton::Left, text.y + 1);
        mouse(&mut h, MouseEventKind::Down(left), text.x + 4, y);
        mouse(&mut h, MouseEventKind::Drag(left), text.x + 8, y);
        mouse(&mut h, MouseEventKind::Up(left), text.x + 8, y);
        ctrl(&mut h, 'x');
        ctrl(&mut h, 'v');
        ctrl(&mut h, 'v');
        assert_eq!(line(&mut h), "    oneXoneX();");
        ctrl(&mut h, 's');
        let path = repo.join("src/main.rs");
        let saved = "fn main() {\r\n    oneXoneX();\r\n}\r\n";
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert_eq!(h.app.editor.unsaved(), 0);

        // Replace everywhere.
        ctrl(&mut h, 'r');
        enter(&mut h, "onex");
        press_key(&mut h, KeyCode::Tab, KeyModifiers::NONE);
        enter(&mut h, "two");
        press_key(&mut h, KeyCode::Enter, KeyModifiers::ALT);
        assert_eq!(line(&mut h), "    twotwo();");
        press_key(&mut h, KeyCode::Esc, KeyModifiers::NONE);

        // Another program changes the file: nothing is overwritten silently.
        std::fs::write(&path, "other\n").unwrap();
        ctrl(&mut h, 's');
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "other\n");
        assert!(h.app.overlay.is_some(), "asks what to do");
        press_key(&mut h, KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            screen(&mut h)
                .iter()
                .any(|r| r.contains("Another program changed"))
        );
        h.app
            .run_editor(crate::editor::EditorAction::Reload(path.clone()));
        assert_eq!(h.app.editor.current().unwrap().doc.text(), "other\n");

        // Without own changes it follows by itself.
        std::fs::write(&path, "third version\n").unwrap();
        let text = |h: &Harness| h.app.editor.files[h.app.editor.at].doc.text();
        assert!(run_until(&mut h, 5000, |h| text(h) == "third version\n").await);

        // Closing asks if something is not saved.
        enter(&mut h, "z");
        ctrl(&mut h, 'w');
        assert_eq!(h.app.editor.files.len(), 1);
        press_key(&mut h, KeyCode::Esc, KeyModifiers::NONE);
        ctrl(&mut h, 'z');
        ctrl(&mut h, 'w');
        assert!(h.app.editor.files.is_empty() && !h.app.editor_in_front());

        // Not text: say so.
        let picture = row(&mut h, "picture.png").unwrap() as u16;
        click(&mut h, 10, picture);
        assert!(h.app.editor.files.is_empty() && h.app.overlay.is_some());
        h.app.overlay = None;

        // New, renamed and deleted.
        h.app.create_path(&repo, "docs/a.md", false).unwrap();
        assert!(row(&mut h, "a.md").is_some());
        assert!(h.app.create_path(&repo, "../x", false).is_err());
        assert!(h.app.create_path(&repo, "base.txt", false).is_err());
        let docs = repo.join("docs");
        assert!(h.app.rename_path(&docs, "src").is_err());
        h.app.rename_path(&docs, "texts").unwrap();
        assert_eq!(h.app.editor.files[0].path, repo.join("texts/a.md"));
        h.app.delete_path(&repo.join("src"));
        assert!(repo.join("src/main.rs").exists(), "full folders stay");

        // Switched off in the settings.
        h.app.cfg.features.file_manager = false;
        assert_eq!(row(&mut h, "Files"), None);
        assert!(!project.is_empty());
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn text_that_was_not_saved_comes_back() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let repo = std::fs::canonicalize(repo).unwrap();
        let state = tmp.path().join("state");
        h.app.store = Some(crate::store::StateStore::in_dir(&state));
        let path = repo.join("base.txt");
        h.app.open_file(&path, false);
        enter(&mut h, "new ");
        h.app.back_up();
        let saved = h.app.saved_editor();
        // The process is gone without saving.
        let mut again = harness_with(fast_cfg(), repo.clone());
        again.app.store = Some(crate::store::StateStore::in_dir(&state));
        again.app.unopened_editor = Some(saved);
        again.app.restore_editor();
        assert!(again.app.editor_in_front());
        assert_eq!(again.app.editor.current().unwrap().doc.text(), "new base\n");
        assert_eq!(again.app.editor.unsaved(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "base\n");
        ctrl(&mut again, 's');
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new base\n");
        let left = std::fs::read_dir(state.join("unsaved")).unwrap().count();
        assert_eq!(left, 0);
        h.app.shutdown_all().await;
        again.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn buttons_show_how_their_command_goes() {
        use crate::run_shells::ButtonAction;
        let tmp = tempfile::tempdir().unwrap();
        let (repo, mut h) = repo_harness(tmp.path());
        let project = h.app.ensure_project_for_path(&repo, true);
        h.app.apply_toolbar_scope(Some(project));
        // Waits for a file, then ends with the code in it.
        let command = "echo it\\'s; while [ ! -s code ]; do sleep 0.05; done; exit $(cat code)";
        h.app
            .save_toolbar_editor(
                None,
                ToolbarScope::Project,
                "Run".into(),
                "▶".into(),
                command.into(),
                Tone::Accent,
                false,
                None,
            )
            .unwrap();
        let id = h.app.projects[0].toolbar[0].id.clone();
        let of = id.clone();
        let mark = move |h: &Harness| {
            let mark = h.app.button_mark(ToolbarScope::Project, &of);
            mark.map_or("", |m| m.0)
        };
        let code = repo.join("code");
        assert_eq!(mark(&h), "");
        h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
        assert!(run_until(&mut h, 5000, |h| mark(h) == "●").await);
        assert!(screen(&mut h).iter().any(|r| r.contains("▶ Run ●")));
        std::fs::write(&code, "3").unwrap();
        assert!(run_until(&mut h, 5000, |h| mark(h) == "✗").await);
        // Again in the same shell, now successful.
        std::fs::write(&code, "0").unwrap();
        h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
        assert!(run_until(&mut h, 8000, |h| mark(h) == "✓").await);
        // Stopped from the menu.
        std::fs::remove_file(&code).unwrap();
        h.app.invoke_toolbar_button(ToolbarScope::Project, &id);
        assert!(run_until(&mut h, 8000, |h| mark(h) == "●").await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.app.on_tick();
        h.app.open_button_menu(ToolbarScope::Project, &id);
        assert!(screen(&mut h).iter().any(|r| r.contains("It is running.")));
        h.app.overlay = None;
        h.app
            .run_button_action(ButtonAction::Stop, ToolbarScope::Project, &id);
        assert!(run_until(&mut h, 5000, |h| mark(h).is_empty()).await);
        let tab = h.app.active;
        let alive = h.app.tabs[tab].terminal.is_alive();
        assert!(alive, "its shell stays");
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn dropped_files_reach_the_program_as_a_paste() {
        use crossterm::event::Event::Paste;
        let tmp = tempfile::tempdir().unwrap();
        let picture = tmp.path().join("my picture.png");
        std::fs::write(&picture, "x").unwrap();
        let mut h = harness();
        let tab = h.app.active;
        let read = |h: &Harness| {
            let text = h.app.terminal_read_value(tab, true, 50).unwrap();
            text["text"].as_str().unwrap().replace('\n', "")
        };
        // Shows what arrives, with the marks of a paste.
        h.app
            .write_terminal(tab, "printf '\\033[?2004h'; stty -icanon; cat -v", true)
            .unwrap();
        let ready = |h: &Harness| {
            let handle = h.app.tabs[tab].terminal.handle.as_ref().unwrap();
            handle.takes_pastes() && handle.foreground_program().is_some()
        };
        assert!(run_until(&mut h, 5000, ready).await, "{}", read(&h));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let uri = konsol_core::file_uri(&picture);
        h.app.handle_event(Paste(uri));
        let shell = format!("^[[200~'{}'^[[201~", picture.display());
        assert!(
            run_until(&mut h, 5000, |h| read(h).contains(&shell)).await,
            "{}",
            read(&h)
        );
        // An agent gets the form that it takes for an attachment.
        h.app.tabs[tab].terminal.agent = Some("claude".into());
        h.app
            .handle_event(Paste(format!("'{}' ", picture.display())));
        let agent = picture.display().to_string().replace(' ', "\\ ");
        let agent = format!("^[[200~{agent}^[[201~");
        assert!(
            run_until(&mut h, 5000, |h| read(h).contains(&agent)).await,
            "{agent} {}",
            read(&h)
        );
        // Other text is a paste as well, unchanged.
        h.app.handle_event(Paste("plain 'text".into()));
        assert!(
            run_until(&mut h, 5000, |h| read(h)
                .contains("^[[200~plain 'text^[[201~"))
            .await
        );
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn the_scrollbar_moves_a_shell_through_its_history() {
        use crossterm::event::{MouseButton::Left, MouseEventKind::*};
        use ratatui::{Terminal, backend::TestBackend};
        let mut h = harness();
        let mut screen = Terminal::new(TestBackend::new(110, 30)).unwrap();
        h.app.draw(&mut screen).unwrap();
        assert!(h.app.hits.scroll_bar.is_none(), "nothing to scroll yet");
        let tab = h.app.active;
        h.app.write_terminal(tab, "seq 1 400", true).unwrap();
        let handle = h.app.tabs[tab].terminal.handle.clone().unwrap();
        assert!(run_until(&mut h, 5000, |_| handle.scrollback_len() > 370).await);
        h.app.draw(&mut screen).unwrap();
        let bar = h.app.hits.scroll_bar.unwrap();
        let area = h.app.hits.center_scroll.unwrap();
        let (start, len) = area.handle().unwrap();
        assert_eq!(start + len, bar.height, "at the end");
        let cell =
            |s: &Terminal<TestBackend>, y| s.backend().buffer()[(bar.x, y)].symbol().to_string();
        assert_eq!(cell(&screen, bar.bottom() - 1), "█");
        assert_eq!(cell(&screen, bar.y), "│");

        // Taking the handle does not move it; the first row is the start.
        mouse(&mut h, Down(Left), bar.x, bar.bottom() - 1);
        assert_eq!(handle.scrollback(), 0);
        mouse(&mut h, Drag(Left), bar.x - 9, bar.y);
        assert_eq!(handle.scrollback(), area.max_top);
        h.app.draw(&mut screen).unwrap();
        assert_eq!(cell(&screen, bar.y), "█");
        assert!(h.app.selection.is_none());
        mouse(&mut h, Drag(Left), bar.x, bar.bottom() + 5);
        mouse(&mut h, Up(Left), bar.x, bar.bottom() + 5);
        assert_eq!((handle.scrollback(), h.app.tabs[tab].scrollback), (0, 0));
        // A click elsewhere on the bar jumps there.
        click(&mut h, bar.x, bar.y + bar.height / 2);
        let middle = handle.scrollback() as i64 - area.max_top as i64 / 2;
        assert!(middle.abs() < 40, "{middle}");
        // Any position leads back to itself.
        for top in 0..=area.max_top {
            let at = konsol_ui::ScrollArea { top, ..area };
            let (start, _) = at.handle().unwrap();
            let again = konsol_ui::ScrollArea {
                top: at.top_at(start),
                ..area
            };
            assert_eq!(again.handle().unwrap().0, start);
            assert_eq!(start == 0, top == 0);
        }

        // A program that scrolls by itself gets the wheel.
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("scroll.sh");
        let text = r#"stty -icanon -echo; printf '\033[?1049h\033[?1000h\033[?1006h'
up=0; down=0; s=
while IFS= read -rsn1 c; do
    s=$s$c; [ "$c" = M ] || continue
    case $s in *'<64;'*) up=$((up+1));; *'<65;'*) down=$((down+1));; esac
    s=; printf '\033[H'; for i in 1 2 3 4 5; do echo "up=$up down=$down."; done
done"#;
        std::fs::write(&script, text).unwrap();
        let run = format!("bash '{}'", script.display());
        h.app.write_terminal(tab, &run, true).unwrap();
        assert!(run_until(&mut h, 5000, |_| handle.takes_mouse()).await);
        tokio::time::sleep(Duration::from_millis(200)).await;
        h.app.draw(&mut screen).unwrap();
        assert!(h.app.hits.scroll_bar.is_none());
        let arrows = h.app.hits.scroll_arrows.unwrap();
        async fn turn(h: &mut Harness) {
            for _ in 0..40 {
                if !h.app.wheel_turning() {
                    return;
                }
                h.app.autoscroll_selection();
                run_until(h, 65, |_| false).await;
            }
            panic!("the wheel does not stop");
        }
        click(&mut h, arrows.x, arrows.y);
        turn(&mut h).await;
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(
            run_until(&mut h, 5000, |h| read(h).contains("up=3 down=0.")).await,
            "{}",
            read(&h)
        );
        // The three turns were counted, so the grip is a bit above the end.
        let end = konsol_ui::Grip::default().rows(arrows);
        h.app.draw(&mut screen).unwrap();
        let blocks = |s: &Terminal<TestBackend>| -> Vec<u16> {
            (arrows.y..arrows.bottom())
                .filter(|y| cell(s, *y) == "█")
                .collect()
        };
        assert_eq!(blocks(&screen).len(), 3);
        let start = blocks(&screen)[0];
        assert!(
            start < end.start && start + 4 > end.start,
            "{start} {end:?}"
        );
        let up = |h: &Harness| h.app.tabs[tab].terminal.wheel.up();
        mouse(&mut h, Down(Left), arrows.x, start + 1);
        assert_eq!(up(&h), 3, "taking it moves nothing");
        mouse(&mut h, Drag(Left), arrows.x, start - 3);
        h.app.draw(&mut screen).unwrap();
        assert_eq!(blocks(&screen)[0], start - 4, "it follows the mouse");
        turn(&mut h).await;
        assert!(up(&h) > 5 && up(&h) < 12, "{}", up(&h));
        assert_eq!(h.app.autoscroll_step(), 0);
        // Held at the start it goes on.
        mouse(&mut h, Drag(Left), arrows.x, 0);
        turn(&mut h).await;
        assert_eq!((h.app.autoscroll_step(), up(&h)), (-1, 30));
        mouse(&mut h, Drag(Left), arrows.x, arrows.bottom() + 3);
        turn(&mut h).await;
        assert_eq!((h.app.autoscroll_step(), up(&h)), (0, 0));
        mouse(&mut h, Up(Left), arrows.x, arrows.bottom() + 3);
        h.app.draw(&mut screen).unwrap();
        assert_eq!(blocks(&screen)[0], end.start);
        assert!(run_until(&mut h, 5000, |h| read(h).contains("up=30 down=")).await);
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn a_new_release_is_offered_in_a_dialog() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut h = harness();
        let mut screen = Terminal::new(TestBackend::new(110, 30)).unwrap();
        let shown = |s: &Terminal<TestBackend>| -> String {
            s.backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect()
        };
        let dir = std::path::Path::new("/opt/tools");
        h.app.pretend_update("v0.0.1", Some(dir));
        h.app.update_time_passes();
        h.app.draw(&mut screen).unwrap();
        assert_eq!(h.app.hits.update, None, "an old one is no news");
        assert!(h.app.overlay.is_none());

        // The dialog waits until nobody types.
        h.app.pretend_update("v99.0.1", Some(dir));
        press(&mut h.app, KeyCode::Char('x'));
        h.app.tick_updates();
        assert!(h.app.overlay.is_none());
        h.app.update_time_passes();
        h.app.draw(&mut screen).unwrap();
        let text = shown(&screen);
        assert!(text.contains("Do you want to install") && text.contains("/opt/tools/konsol"));
        press(&mut h.app, KeyCode::Right);
        press(&mut h.app, KeyCode::Enter);
        assert!(h.app.overlay.is_none(), "later");
        h.app.update_time_passes();
        assert!(h.app.overlay.is_none(), "it asks once");

        // The button in the top bar opens it again.
        let button = h.app.hits.update.unwrap();
        click(&mut h, button.x + 1, button.y);
        press(&mut h.app, KeyCode::Enter);
        assert!(
            h.app.overlay.is_some(),
            "a key that was meant for the shell"
        );
        h.app.pretend_progress(5_000_000, 10_000_000);
        h.app.draw(&mut screen).unwrap();
        let text = shown(&screen);
        assert!(
            text.contains("5.0 of 10.0 MB") && text.contains(" 47 %"),
            "{text}"
        );
        let blue = ratatui::style::Color::Rgb(59, 130, 246);
        let cells = &screen.backend().buffer().content;
        let full = cells.iter().filter(|c| c.symbol() == "█" && c.fg == blue);
        assert!((24..30).contains(&full.count()));

        h.app.pretend_installed("v99.0.1", Some("no space"));
        h.app.draw(&mut screen).unwrap();
        let text = shown(&screen);
        assert!(text.contains("no space") && text.contains("Try again"));
        h.app.pretend_installed("v99.0.1", None);
        h.app.draw(&mut screen).unwrap();
        assert!(shown(&screen).contains("100 %"));
        h.app.overlay = None;

        h.app.pretend_update("v99.0.2", None);
        h.app.update_time_passes();
        h.app.draw(&mut screen).unwrap();
        assert!(shown(&screen).contains("brew upgrade konsol"));
        h.app.shutdown_all().await;
    }

    #[tokio::test]
    async fn copied_texts_can_be_pasted_again() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut h = harness();
        let mut screen = Terminal::new(TestBackend::new(110, 30)).unwrap();
        for text in ["echo first", "two\nlines", "echo first"] {
            h.app.copy_text_to_clipboard(text);
        }
        h.app.draw(&mut screen).unwrap();
        let find = |h: &Harness, token: &str| {
            h.app
                .hits
                .toolbar_hits
                .iter()
                .find(|(_, t)| t == token)
                .map(|(r, _)| *r)
        };
        let button = find(&h, "@tb:clipboard").unwrap();
        assert!(find(&h, "@tb:add").unwrap().x < button.x);
        click(&mut h, button.x + 1, button.y);
        h.app.draw(&mut screen).unwrap();
        let shown = format!("{:?}", screen.backend().buffer());
        assert!(shown.contains("two lines") && shown.contains("2 lines"));
        assert_eq!(shown.matches("echo first").count(), 1, "no doubles");
        // The newest text comes first.
        let key = |h: &mut Harness, code| {
            h.app
                .handle_event(crossterm::event::Event::Key(KeyEvent::new(
                    code,
                    KeyModifiers::NONE,
                )));
        };
        key(&mut h, KeyCode::Enter);
        assert!(h.app.overlay.is_none());
        let tab = h.app.active;
        let read =
            |h: &Harness| h.app.terminal_read_value(tab, true, 50).unwrap()["text"].to_string();
        assert!(run_until(&mut h, 5000, |h| read(h).contains("echo first")).await);
        h.app.run_action(crate::extras::Action::ClearCopied);
        assert!(h.app.copied.is_empty());

        h.app.cfg.features.clipboard_history = false;
        h.app.copy_text_to_clipboard("secret");
        assert!(h.app.copied.is_empty());
        h.app.draw(&mut screen).unwrap();
        assert!(find(&h, "@tb:clipboard").is_none());
        h.app.shutdown_all().await;
    }
}
