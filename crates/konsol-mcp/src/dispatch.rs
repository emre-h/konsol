//! Maps MCP tool calls onto [`AppCommand`]s and implements the few composite
//! tools (`terminal_wait`) that poll the app.

use std::time::{Duration, Instant};

use konsol_core::{
    ActionSpec, AppCommand, CallerIdentity, CommandBus, EffortLevel, PermissionDecision,
    PermissionPolicy, RuntimeKind, SendMode, Side, TabSpec, TaskRole, TaskScope, TaskSpec,
    TaskStatus, Tone, ToolbarButton, ToolbarScope, Widget, WidgetBody, WidgetPatch,
};

use regex::Regex;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::protocol::{RpcError, ToolCallResult};

/// Identity inferred from the MCP HTTP request (`/mcp?task=...&tab=...&token=...`
/// or `X-Konsol-Task-Id` / `X-Konsol-Tab-Id` / `X-Konsol-Token` headers).
pub type CallerContext = CallerIdentity;

#[derive(Deserialize)]
struct ToolbarGetArgs {
    scope: Option<String>,
    cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum IconInput {
    Single(String),
    Lines(Vec<String>),
}

#[derive(Deserialize)]
struct ToolbarButtonInput {
    id: Option<String>,
    label: String,
    icon: Option<IconInput>,
    #[serde(default)]
    icon_only: bool,
    description: Option<String>,
    tone: Option<String>,
    action: ActionSpec,
}

#[derive(Deserialize)]
struct ToolbarUpsertArgs {
    scope: Option<String>,
    cwd: Option<String>,
    button: ToolbarButtonInput,
}

#[derive(Deserialize)]
struct ToolbarRemoveArgs {
    id: String,
    scope: Option<String>,
    cwd: Option<String>,
}

fn yes() -> bool {
    true
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T, RpcError> {
    serde_json::from_value(args).map_err(|e| RpcError::InvalidParams(e.to_string()))
}

async fn run_as(
    bus: &CommandBus,
    caller: &CallerContext,
    command: AppCommand,
) -> Result<ToolCallResult, RpcError> {
    match bus.call_as(caller.clone(), command).await {
        Ok(value) => Ok(ToolCallResult::ok(value)),
        Err(err) => Ok(ToolCallResult::error(err.to_string())),
    }
}

#[derive(Deserialize)]
struct UiAddWidgetArgs {
    #[serde(default)]
    tab: Option<String>,
    side: Side,
    widget: Widget,
}

#[derive(Deserialize)]
struct UiUpdateWidgetArgs {
    #[serde(default)]
    tab: Option<String>,
    side: Side,
    widget_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    body: Option<WidgetBody>,
}

#[derive(Deserialize)]
struct UiRemoveWidgetArgs {
    #[serde(default)]
    tab: Option<String>,
    side: Side,
    widget_id: String,
}

#[derive(Deserialize)]
struct UiClearPanelArgs {
    #[serde(default)]
    tab: Option<String>,
    side: Side,
    #[serde(default = "yes")]
    keep_system: bool,
}

#[derive(Deserialize)]
struct UiSetPanelTitleArgs {
    #[serde(default)]
    tab: Option<String>,
    side: Side,
    title: String,
}

#[derive(Deserialize)]
struct UiRegisterDialogArgs {
    #[serde(default)]
    id: Option<String>,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    fields: Vec<konsol_core::CustomDialogField>,
    buttons: Vec<konsol_core::CustomDialogButton>,
}

#[derive(Deserialize)]
struct UiRemoveDialogArgs {
    dialog_id: String,
}

#[derive(Deserialize)]
struct UiOpenDialogArgs {
    dialog_id: String,
}

#[derive(Deserialize)]
struct ActionInvokeArgs {
    action_id: String,
}

#[derive(Deserialize)]
struct NotifyArgs {
    message: String,
    #[serde(default)]
    level: Option<String>,
}

#[derive(Deserialize)]
struct TabCreateArgs {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default = "yes")]
    activate: bool,
}

#[derive(Deserialize)]
struct TabSelectArgs {
    tab: String,
}

#[derive(Deserialize)]
struct TabRenameArgs {
    tab: String,
    title: String,
}

#[derive(Deserialize)]
struct TabCloseArgs {
    tab: String,
}

#[derive(Deserialize)]
struct TerminalSendArgs {
    #[serde(default)]
    tab: Option<String>,
    text: String,
    #[serde(default = "yes")]
    submit: bool,
}

#[derive(Deserialize)]
struct TerminalKeyArgs {
    #[serde(default)]
    tab: Option<String>,
    key: String,
}

#[derive(Deserialize)]
struct TerminalReadArgs {
    #[serde(default)]
    tab: Option<String>,
    #[serde(default)]
    include_scrollback: bool,
    #[serde(default)]
    max_lines: Option<usize>,
}

#[derive(Deserialize)]
struct TerminalWaitArgs {
    #[serde(default)]
    tab: Option<String>,
    until: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    idle_ms: Option<u64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    fresh: Option<bool>,
}

#[derive(Deserialize)]
struct TerminalInterruptArgs {
    #[serde(default)]
    tab: Option<String>,
}

#[derive(Deserialize)]
struct TaskGetArgs {
    task: String,
}

#[derive(Deserialize)]
struct TaskSendArgs {
    task: String,
    text: String,
    #[serde(default = "yes")]
    submit: bool,
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Deserialize)]
struct TaskInterruptArgs {
    task: String,
}

#[derive(Deserialize)]
struct TaskCancelArgs {
    task: String,
    #[serde(default)]
    close_tab: bool,
    #[serde(default)]
    cascade: Option<bool>,
}

#[derive(Deserialize)]
struct DelegateTaskArgs {
    #[serde(default)]
    parent: Option<String>,
    title: String,
    prompt: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    role: Option<TaskRole>,
    #[serde(default)]
    scope: Option<TaskScope>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    verify_cmd: Option<String>,
    #[serde(default)]
    max_verify_retries: Option<u32>,
    #[serde(default)]
    permission_policy: Option<PermissionPolicy>,
    #[serde(default)]
    runtime: Option<RuntimeKind>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: EffortLevel,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
struct TaskWaitArgs {
    task: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
struct TaskSetStatusArgs {
    #[serde(default)]
    task: Option<String>,
    status: String,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Deserialize)]
struct TaskCompleteArgs {
    #[serde(default)]
    task: Option<String>,
    summary: String,
    #[serde(default)]
    files_changed: Vec<String>,
    #[serde(default)]
    verification: Option<String>,
    #[serde(default)]
    risks: Vec<String>,
    #[serde(default)]
    followups: Vec<String>,
}

#[derive(Deserialize)]
struct TaskVerifyArgs {
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    command: Option<String>,
}

#[derive(Deserialize)]
struct PermissionListArgs {
    #[serde(default)]
    pending_only: bool,
}

#[derive(Deserialize)]
struct PermissionRespondArgs {
    request_id: String,
    decision: String,
}

#[derive(Deserialize)]
struct OrchestrationStartAgentArgs {
    #[serde(default)]
    orch_id: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

#[derive(Deserialize)]
struct TaskOrchestrateArgs {
    tasks: Vec<TaskSpec>,
    #[serde(default)]
    activate: bool,
}

#[derive(Deserialize)]
struct MessageSendArgs {
    #[serde(default)]
    from: Option<String>,
    to: String,
    message: String,
    #[serde(default)]
    deliver: bool,
}

#[derive(Deserialize)]
struct MessageInboxArgs {
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    unread_only: bool,
    #[serde(default)]
    mark_read: bool,
}

#[derive(Deserialize)]
struct WorktreeCreateArgs {
    #[serde(default)]
    repo: Option<String>,
    name: String,
    #[serde(default)]
    base: Option<String>,
}

#[derive(Deserialize)]
struct WorktreeListArgs {
    #[serde(default)]
    repo: Option<String>,
}

#[derive(Deserialize)]
struct WorktreeRemoveArgs {
    path: String,
    #[serde(default)]
    force: bool,
    #[serde(default = "yes")]
    delete_branch: bool,
}

#[derive(Deserialize)]
struct WorktreeMergeArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    target_branch: Option<String>,
    #[serde(default)]
    squash: bool,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    remove_after: bool,
}

#[derive(Deserialize)]
struct GitDiffArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    task: Option<String>,
    #[serde(default)]
    max_chars: Option<usize>,
}

/// Execute a tool by name. Protocol-level failures (unknown tool, bad
/// arguments) become JSON-RPC errors; runtime failures become tool results
/// with `isError: true`.
pub async fn call_tool(
    bus: &CommandBus,
    name: &str,
    arguments: Value,
    caller: &CallerContext,
) -> Result<ToolCallResult, RpcError> {
    let args = if arguments.is_null() {
        json!({})
    } else {
        arguments
    };
    if !args.is_object() {
        return Err(RpcError::InvalidParams(
            "arguments must be a JSON object".into(),
        ));
    }

    match name {
        "konsol_get_state" => run_as(bus, caller, AppCommand::Snapshot).await,
        "ui_add_widget" => {
            let a: UiAddWidgetArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::UiAddWidget {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    side: a.side,
                    widget: a.widget,
                },
            )
            .await
        }
        "ui_update_widget" => {
            let a: UiUpdateWidgetArgs = parse(args)?;
            if a.title.is_none() && a.subtitle.is_none() && a.body.is_none() {
                return Err(RpcError::InvalidParams(
                    "ui_update_widget needs at least one of title, subtitle or body".into(),
                ));
            }
            run_as(
                bus,
                caller,
                AppCommand::UiUpdateWidget {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    side: a.side,
                    widget_id: a.widget_id,
                    patch: WidgetPatch {
                        title: a.title,
                        subtitle: a.subtitle,
                        body: a.body,
                    },
                },
            )
            .await
        }
        "ui_remove_widget" => {
            let a: UiRemoveWidgetArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::UiRemoveWidget {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    side: a.side,
                    widget_id: a.widget_id,
                },
            )
            .await
        }
        "ui_clear_panel" => {
            let a: UiClearPanelArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::UiClearPanel {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    side: a.side,
                    keep_system: a.keep_system,
                },
            )
            .await
        }
        "ui_set_panel_title" => {
            let a: UiSetPanelTitleArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::UiSetPanelTitle {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    side: a.side,
                    title: a.title,
                },
            )
            .await
        }
        "ui_register_dialog" => {
            let a: UiRegisterDialogArgs = parse(args)?;
            let mut dialog = konsol_core::CustomDialog {
                id: a.id.unwrap_or_default(),
                title: a.title,
                body: a.body,
                fields: a.fields,
                buttons: a.buttons,
            };
            if dialog.id.trim().is_empty() {
                dialog.id = caller
                    .tab_id
                    .clone()
                    .map(|t| format!("dlg-{t}"))
                    .unwrap_or_else(|| "dlg-1".to_string());
            }
            run_as(bus, caller, AppCommand::UiRegisterDialog { dialog }).await
        }
        "ui_remove_dialog" => {
            let a: UiRemoveDialogArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::UiRemoveDialog {
                    dialog_id: a.dialog_id,
                },
            )
            .await
        }
        "ui_open_dialog" => {
            let a: UiOpenDialogArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::UiOpenDialog {
                    dialog_id: a.dialog_id,
                },
            )
            .await
        }
        "action_invoke" => {
            let a: ActionInvokeArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::ActionInvoke {
                    action_id: a.action_id,
                },
            )
            .await
        }
        "notify" => {
            let a: NotifyArgs = parse(args)?;
            let level = match a.level.as_deref() {
                Some(raw) => Tone::parse(raw)
                    .ok_or_else(|| RpcError::InvalidParams(format!("unknown level '{raw}'")))?,
                None => Tone::Info,
            };
            run_as(
                bus,
                caller,
                AppCommand::Notify {
                    message: a.message,
                    level,
                },
            )
            .await
        }
        "tab_create" => {
            let a: TabCreateArgs = parse(args)?;
            if a.command.is_some() && a.agent.is_some() {
                return Err(RpcError::InvalidParams(
                    "tab_create accepts either command or agent, not both".into(),
                ));
            }
            run_as(
                bus,
                caller,
                AppCommand::TabCreate {
                    spec: TabSpec {
                        title: a.title,
                        command: a.command,
                        agent: a.agent,
                        cwd: a.cwd,
                    },
                    activate: a.activate,
                },
            )
            .await
        }
        "tab_select" => {
            let a: TabSelectArgs = parse(args)?;
            run_as(bus, caller, AppCommand::TabSelect { tab: a.tab }).await
        }
        "tab_rename" => {
            let a: TabRenameArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::TabRename {
                    tab: a.tab,
                    title: a.title,
                },
            )
            .await
        }
        "tab_close" => {
            let a: TabCloseArgs = parse(args)?;
            run_as(bus, caller, AppCommand::TabClose { tab: a.tab }).await
        }
        "tab_list" => run_as(bus, caller, AppCommand::TabList).await,
        "terminal_send" => {
            let a: TerminalSendArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::TerminalSend {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    text: a.text,
                    submit: a.submit,
                },
            )
            .await
        }
        "terminal_key" => {
            let a: TerminalKeyArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::TerminalKey {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    key: a.key,
                },
            )
            .await
        }
        "terminal_read" => {
            let a: TerminalReadArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::TerminalRead {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                    include_scrollback: a.include_scrollback,
                    max_lines: a.max_lines.unwrap_or(400).clamp(1, 5000),
                },
            )
            .await
        }
        "terminal_wait" => {
            let mut a: TerminalWaitArgs = parse(args)?;
            if a.tab.is_none() {
                a.tab = caller.tab_id.clone();
            }
            terminal_wait(bus, caller, a).await
        }
        "terminal_interrupt" => {
            let a: TerminalInterruptArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::TerminalInterrupt {
                    tab: a.tab.or_else(|| caller.tab_id.clone()),
                },
            )
            .await
        }
        "task_create" => {
            let mut spec: TaskSpec = parse(args)?;
            if spec.parent.is_none() && caller.task_id.is_some() {
                spec.parent = caller.task_id.clone();
            }
            let activate = spec.activate.unwrap_or(false);
            run_as(bus, caller, AppCommand::TaskCreate { spec, activate }).await
        }
        "task_orchestrate" => {
            let mut a: TaskOrchestrateArgs = parse(args)?;
            if let Some(caller_task) = &caller.task_id {
                for spec in &mut a.tasks {
                    if spec.parent.is_none() {
                        spec.parent = Some(caller_task.clone());
                    }
                }
            }
            run_as(
                bus,
                caller,
                AppCommand::TaskOrchestrate {
                    tasks: a.tasks,
                    activate: a.activate,
                },
            )
            .await
        }
        "orchestration_start_agent" => {
            let a: OrchestrationStartAgentArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::OrchestrationStartAgent {
                    orch_id: a.orch_id,
                    agent: a.agent,
                },
            )
            .await
        }
        "task_list" => run_as(bus, caller, AppCommand::TaskList).await,
        "task_get" => {
            let a: TaskGetArgs = parse(args)?;
            run_as(bus, caller, AppCommand::TaskGet { task: a.task }).await
        }
        "task_send" => {
            let a: TaskSendArgs = parse(args)?;
            let mode = match a.mode.as_deref() {
                Some(raw) => SendMode::parse(raw).ok_or_else(|| {
                    RpcError::InvalidParams(format!(
                        "unknown mode '{raw}'; use auto, steer or queue"
                    ))
                })?,
                None => SendMode::Auto,
            };
            run_as(
                bus,
                caller,
                AppCommand::TaskSend {
                    task: a.task,
                    text: a.text,
                    submit: a.submit,
                    mode,
                },
            )
            .await
        }
        "task_interrupt" => {
            let a: TaskInterruptArgs = parse(args)?;
            run_as(bus, caller, AppCommand::TaskInterrupt { task: a.task }).await
        }
        "task_cancel" => {
            let a: TaskCancelArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::TaskCancel {
                    task: a.task,
                    close_tab: a.close_tab,
                    cascade: a.cascade.unwrap_or(true),
                },
            )
            .await
        }
        "delegate_task" => {
            let a: DelegateTaskArgs = parse(args)?;
            let prompt = a.prompt.trim().to_string();
            if prompt.is_empty() {
                return Err(RpcError::InvalidParams(
                    "delegate_task requires a non-empty prompt".into(),
                ));
            }
            let parent = a
                .parent
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .or_else(|| caller.task_id.clone())
                .unwrap_or_else(|| "orchestrator".to_string());
            let spec = TaskSpec {
                title: a.title,
                prompt: Some(prompt),
                agent: a.agent,
                command: None,
                cwd: a.cwd,
                worktree: a.worktree,
                base: a.base,
                activate: Some(false),
                parent: Some(parent.clone()),
                role: a.role,
                scope: a.scope,
                depends_on: a.depends_on,
                verify_cmd: a.verify_cmd,
                max_verify_retries: a.max_verify_retries,
                permission_policy: a.permission_policy,
                runtime: a.runtime,
                model: a.model,
                effort: a.effort,
                orchestration_id: None,
                resume_session_id: None,
            };
            let created = match bus
                .call_as(
                    caller.clone(),
                    AppCommand::TaskCreate {
                        spec,
                        activate: false,
                    },
                )
                .await
            {
                Ok(v) => v,
                Err(err) => return Ok(ToolCallResult::error(err.to_string())),
            };
            if !a.wait {
                return Ok(ToolCallResult::ok(json!({
                    "task": created["task"],
                    "task_id": created["task_id"],
                    "tab_id": created["tab_id"],
                    "parent": parent,
                    "waiting": false,
                    "note": "The child runs in the background. When it finishes, Konsol posts its result to the parent's inbox (message_inbox { task: <parent> }) and, if the parent is an open task, queues a wake-up prompt for it.",
                })));
            }
            let task_ref = created["task_id"].as_str().unwrap_or_default().to_string();
            let timeout = a.timeout_ms.unwrap_or(300_000).clamp(1_000, 3_600_000);
            let mut result = wait_for_task(bus, caller, &task_ref, timeout).await?;
            if let Some(obj) = result.structured.as_mut().and_then(Value::as_object_mut) {
                obj.insert("task_id".into(), created["task_id"].clone());
                obj.insert("tab_id".into(), created["tab_id"].clone());
                obj.insert("parent".into(), json!(parent));
                obj.insert("worktree".into(), created["worktree"].clone());
            }
            Ok(result)
        }
        "task_wait" => {
            let a: TaskWaitArgs = parse(args)?;
            let timeout = a.timeout_ms.unwrap_or(300_000).clamp(1_000, 3_600_000);
            return wait_for_task(bus, caller, &a.task, timeout).await;
        }
        "task_set_status" => {
            let a: TaskSetStatusArgs = parse(args)?;
            let task = a
                .task
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| caller.task_id.clone())
                .ok_or_else(|| {
                    RpcError::InvalidParams(
                        "task_set_status requires `task` (or a per-task MCP URL)".into(),
                    )
                })?;
            let status = TaskStatus::parse(&a.status).ok_or_else(|| {
                RpcError::InvalidParams(format!(
                    "unknown task status '{}'; use queued, starting, working, waiting, done, failed or cancelled",
                    a.status
                ))
            })?;
            run_as(
                bus,
                caller,
                AppCommand::TaskSetStatus {
                    task,
                    status,
                    note: a.note,
                },
            )
            .await
        }
        "task_complete" => {
            let a: TaskCompleteArgs = parse(args)?;
            let task = a
                .task
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| caller.task_id.clone())
                .ok_or_else(|| {
                    RpcError::InvalidParams(
                        "task_complete requires `task` (or a per-task MCP URL)".into(),
                    )
                })?;
            run_as(
                bus,
                caller,
                AppCommand::TaskComplete {
                    task,
                    summary: a.summary,
                    files_changed: a.files_changed,
                    verification: a.verification,
                    risks: a.risks,
                    followups: a.followups,
                },
            )
            .await
        }
        "task_verify" => {
            let a: TaskVerifyArgs = parse(args)?;
            let task = a
                .task
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| caller.task_id.clone())
                .ok_or_else(|| {
                    RpcError::InvalidParams(
                        "task_verify requires `task` (or a per-task MCP URL)".into(),
                    )
                })?;
            run_as(
                bus,
                caller,
                AppCommand::TaskVerify {
                    task,
                    command: a.command,
                },
            )
            .await
        }
        "permission_list" => {
            let a: PermissionListArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::PermissionList {
                    pending_only: a.pending_only,
                },
            )
            .await
        }
        "permission_respond" => {
            let a: PermissionRespondArgs = parse(args)?;
            let decision = PermissionDecision::parse(&a.decision).ok_or_else(|| {
                RpcError::InvalidParams(format!(
                    "unknown decision '{}'; use allow_once, allow_always or reject",
                    a.decision
                ))
            })?;
            run_as(
                bus,
                caller,
                AppCommand::PermissionRespond {
                    request_id: a.request_id,
                    decision,
                },
            )
            .await
        }
        "message_send" => {
            let a: MessageSendArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::MessageSend {
                    from: a.from.or_else(|| caller.task_id.clone()),
                    to: a.to,
                    message: a.message,
                    deliver: a.deliver,
                },
            )
            .await
        }
        "message_inbox" => {
            let a: MessageInboxArgs = parse(args)?;
            let task = a
                .task
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| caller.task_id.clone())
                .ok_or_else(|| {
                    RpcError::InvalidParams(
                        "message_inbox requires `task` (or a per-task MCP URL)".into(),
                    )
                })?;
            run_as(
                bus,
                caller,
                AppCommand::MessageInbox {
                    task,
                    unread_only: a.unread_only,
                    mark_read: a.mark_read,
                },
            )
            .await
        }
        "worktree_create" => {
            let a: WorktreeCreateArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::WorktreeCreate {
                    repo: a.repo,
                    name: a.name,
                    base: a.base,
                },
            )
            .await
        }
        "worktree_list" => {
            let a: WorktreeListArgs = parse(args)?;
            run_as(bus, caller, AppCommand::WorktreeList { repo: a.repo }).await
        }
        "worktree_remove" => {
            let a: WorktreeRemoveArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::WorktreeRemove {
                    path: a.path,
                    force: a.force,
                    delete_branch: a.delete_branch,
                },
            )
            .await
        }
        "worktree_merge" => {
            let a: WorktreeMergeArgs = parse(args)?;
            let task = a.task.or_else(|| {
                if a.path.is_none() {
                    caller.task_id.clone()
                } else {
                    None
                }
            });
            run_as(
                bus,
                caller,
                AppCommand::WorktreeMerge {
                    path: a.path,
                    task,
                    target_branch: a.target_branch,
                    squash: a.squash,
                    message: a.message,
                    remove_after: a.remove_after,
                },
            )
            .await
        }
        "git_diff" => {
            let a: GitDiffArgs = parse(args)?;
            let task = a.task.or_else(|| {
                if a.path.is_none() {
                    caller.task_id.clone()
                } else {
                    None
                }
            });
            run_as(
                bus,
                caller,
                AppCommand::GitDiff {
                    path: a.path,
                    task,
                    max_chars: a.max_chars.unwrap_or(40_000).clamp(1_000, 500_000),
                },
            )
            .await
        }
        "toolbar_get" => {
            let a: ToolbarGetArgs = parse(args)?;
            run_as(
                bus,
                caller,
                AppCommand::ToolbarGet {
                    scope: a.scope,
                    cwd: a.cwd,
                },
            )
            .await
        }
        "toolbar_upsert_button" => {
            let a: ToolbarUpsertArgs = parse(args)?;
            let scope = match a.scope.as_deref() {
                Some(raw) => ToolbarScope::parse(raw).ok_or_else(|| {
                    RpcError::InvalidParams(format!(
                        "invalid toolbar scope '{raw}'; use 'global' or 'project'"
                    ))
                })?,
                None => ToolbarScope::Project,
            };
            let icon: Vec<String> = match a.button.icon {
                Some(IconInput::Single(s)) => {
                    let trimmed = s.trim().to_string();
                    if trimmed.is_empty() {
                        Vec::new()
                    } else if trimmed.contains('\n') {
                        trimmed.lines().take(2).map(str::to_string).collect()
                    } else {
                        vec![trimmed]
                    }
                }
                Some(IconInput::Lines(lines)) => lines
                    .into_iter()
                    .filter(|l| !l.trim().is_empty())
                    .take(2)
                    .collect(),
                None => Vec::new(),
            };
            let tone = a
                .button
                .tone
                .as_deref()
                .and_then(Tone::parse)
                .unwrap_or(Tone::Accent);
            let button = ToolbarButton {
                id: a.button.id.unwrap_or_default(),
                label: a.button.label,
                icon,
                description: a.button.description,
                tone,
                icon_only: a.button.icon_only,
                action: a.button.action,
            };
            button.validate().map_err(RpcError::InvalidParams)?;
            button.action.validate().map_err(RpcError::InvalidParams)?;
            run_as(
                bus,
                caller,
                AppCommand::ToolbarUpsertButton {
                    scope,
                    cwd: a.cwd,
                    button,
                },
            )
            .await
        }
        "toolbar_remove_button" => {
            let a: ToolbarRemoveArgs = parse(args)?;
            let scope = match a.scope.as_deref() {
                Some(raw) => ToolbarScope::parse(raw).ok_or_else(|| {
                    RpcError::InvalidParams(format!(
                        "invalid toolbar scope '{raw}'; use 'global' or 'project'"
                    ))
                })?,
                None => ToolbarScope::Project,
            };
            run_as(
                bus,
                caller,
                AppCommand::ToolbarRemoveButton {
                    scope,
                    cwd: a.cwd,
                    id: a.id,
                },
            )
            .await
        }
        other => Err(RpcError::InvalidParams(format!("unknown tool '{other}'"))),
    }
}

/// Poll a task until it reaches a terminal status (done/failed/cancelled) or
/// the timeout expires. Used by `task_wait` and `delegate_task { wait: true }`.
async fn wait_for_task(
    bus: &CommandBus,
    caller: &CallerContext,
    task_ref: &str,
    timeout_ms: u64,
) -> Result<ToolCallResult, RpcError> {
    let started = Instant::now();
    loop {
        let snap = match bus
            .call_as(
                caller.clone(),
                AppCommand::TaskGet {
                    task: task_ref.to_string(),
                },
            )
            .await
        {
            Ok(v) => v,
            Err(err) => return Ok(ToolCallResult::error(err.to_string())),
        };
        let status = snap
            .get("task")
            .and_then(|t| t.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if matches!(status.as_str(), "done" | "failed" | "cancelled") {
            let screen = snap
                .get("tab_snapshot")
                .and_then(|s| s.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let chars: Vec<char> = screen.chars().collect();
            let start = chars.len().saturating_sub(1600);
            let screen_tail: String = chars[start..].iter().collect();
            return Ok(ToolCallResult::ok(json!({
                "timed_out": false,
                "elapsed_ms": elapsed_ms,
                "status": status,
                "task": snap.get("task"),
                "screen_tail": screen_tail,
                "result_message_posted": true,
            })));
        }
        if elapsed_ms >= timeout_ms {
            return Ok(ToolCallResult::ok(json!({
                "timed_out": true,
                "elapsed_ms": elapsed_ms,
                "status": status,
                "task": snap.get("task"),
            })));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn terminal_wait(
    bus: &CommandBus,
    caller: &CallerContext,
    a: TerminalWaitArgs,
) -> Result<ToolCallResult, RpcError> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Text,
        Regex,
        Idle,
        Exit,
    }
    let mode = match a.until.trim().to_ascii_lowercase().as_str() {
        "text" => Mode::Text,
        "regex" | "pattern" => Mode::Regex,
        "idle" => Mode::Idle,
        "exit" => Mode::Exit,
        other => {
            return Err(RpcError::InvalidParams(format!(
                "unknown until mode '{other}'; use text, regex, idle or exit"
            )));
        }
    };
    let needle = a.text.clone().unwrap_or_default();
    if mode == Mode::Text && needle.is_empty() {
        return Err(RpcError::InvalidParams(
            "until=text requires a non-empty 'text'".into(),
        ));
    }
    let regex = if mode == Mode::Regex {
        let source = a
            .pattern
            .clone()
            .or_else(|| a.text.clone())
            .unwrap_or_default();
        if source.is_empty() {
            return Err(RpcError::InvalidParams(
                "until=regex requires 'pattern'".into(),
            ));
        }
        Some(
            Regex::new(&source)
                .map_err(|e| RpcError::InvalidParams(format!("invalid regex: {e}")))?,
        )
    } else {
        None
    };
    let idle_threshold = a.idle_ms.unwrap_or(1_500).clamp(100, 600_000);
    let timeout_ms = a.timeout_ms.unwrap_or(30_000).clamp(100, 600_000);
    let fresh = a.fresh.unwrap_or(false);
    let started = Instant::now();

    let read_command = || AppCommand::TerminalRead {
        tab: a.tab.clone(),
        include_scrollback: false,
        max_lines: 400,
    };

    let first = match bus.call_as(caller.clone(), read_command()).await {
        Ok(v) => v,
        Err(e) => return Ok(ToolCallResult::error(e.to_string())),
    };
    let baseline = first.get("bytes_read").and_then(Value::as_u64).unwrap_or(0);

    loop {
        let snap = match bus.call_as(caller.clone(), read_command()).await {
            Ok(v) => v,
            Err(e) => return Ok(ToolCallResult::error(e.to_string())),
        };
        let text = snap.get("text").and_then(Value::as_str).unwrap_or("");
        let alive = snap.get("alive").and_then(Value::as_bool).unwrap_or(false);
        let bytes = snap.get("bytes_read").and_then(Value::as_u64).unwrap_or(0);
        let idle_ms = snap.get("idle_ms").and_then(Value::as_u64).unwrap_or(0);
        let has_new_output = !fresh || bytes > baseline;

        let (matched, reason): (bool, &str) = match mode {
            Mode::Text => (has_new_output && text.contains(&needle), "text"),
            Mode::Regex => (
                has_new_output && regex.as_ref().is_some_and(|re| re.is_match(text)),
                "regex",
            ),
            Mode::Idle => (has_new_output && idle_ms >= idle_threshold, "idle"),
            Mode::Exit => (!alive, "exit"),
        };

        if matched {
            return Ok(ToolCallResult::ok(json!({
                "matched": true,
                "reason": reason,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "tab_id": snap.get("tab_id"),
                "terminal_id": snap.get("terminal_id"),
                "alive": alive,
                "screen": text,
            })));
        }
        if !alive && mode != Mode::Exit {
            return Ok(ToolCallResult::ok(json!({
                "matched": false,
                "reason": "exited",
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "tab_id": snap.get("tab_id"),
                "terminal_id": snap.get("terminal_id"),
                "alive": false,
                "exit_code": snap.get("exit_code"),
                "screen": text,
            })));
        }
        if started.elapsed().as_millis() as u64 >= timeout_ms {
            return Ok(ToolCallResult::ok(json!({
                "matched": false,
                "reason": "timeout",
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "tab_id": snap.get("tab_id"),
                "terminal_id": snap.get("terminal_id"),
                "alive": alive,
                "screen": text,
            })));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

/// Validate that a spec is well-formed before handing it to the app.
pub fn validate_action(action: &ActionSpec) -> Result<(), String> {
    action.validate()
}

/// Placeholder hook reserved for future composite tools.
pub fn widget_body_kind(body: &WidgetBody) -> &'static str {
    body.kind_name()
}
