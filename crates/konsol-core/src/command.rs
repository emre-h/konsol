//! Command protocol between the MCP server (and other frontends) and the
//! single-owner TUI application loop.
//!
//! The app owns all mutable state. Frontends never touch state directly: they
//! send an [`AppCommand`] over a [`CommandBus`] and receive a JSON result.

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::model::{
    CustomDialog, PermissionDecision, SendMode, Side, TabSpec, TaskSpec, TaskStatus, Tone,
    ToolbarButton, ToolbarScope, Widget, WidgetBody,
};

/// Error returned by a command execution. This is a *tool* error for MCP
/// (`isError: true`), not a protocol error.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct CommandError(pub String);

impl CommandError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

pub type CommandResult = Result<Value, CommandError>;

/// Partial update for an existing widget. `None` means "leave unchanged".
#[derive(Debug, Clone, Default)]
pub struct WidgetPatch {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub body: Option<WidgetBody>,
}

/// Every mutation or query the app understands.
#[derive(Debug, Clone)]
pub enum AppCommand {
    /// Full workspace snapshot (tabs, panels, widgets, tasks, worktrees...).
    Snapshot,

    // ----- UI / sidebars -------------------------------------------------
    UiAddWidget {
        tab: Option<String>,
        side: Side,
        widget: Widget,
    },
    UiUpdateWidget {
        tab: Option<String>,
        side: Side,
        widget_id: String,
        patch: WidgetPatch,
    },
    /// Internal: complete replacement after a patch was merged.
    UiReplaceWidget {
        tab: Option<String>,
        side: Side,
        widget_id: String,
        widget: Widget,
    },
    UiRemoveWidget {
        tab: Option<String>,
        side: Side,
        widget_id: String,
    },
    UiClearPanel {
        tab: Option<String>,
        side: Side,
        keep_system: bool,
    },
    UiSetPanelTitle {
        tab: Option<String>,
        side: Side,
        title: String,
    },
    /// Register or replace an agent-defined custom dialog.
    UiRegisterDialog {
        dialog: CustomDialog,
    },
    /// Remove a registered custom dialog.
    UiRemoveDialog {
        dialog_id: String,
    },
    /// Open a registered custom dialog as a modal overlay.
    UiOpenDialog {
        dialog_id: String,
    },
    ActionInvoke {
        action_id: String,
    },
    Notify {
        message: String,
        level: Tone,
    },

    // ----- tabs & terminals ----------------------------------------------
    TabCreate {
        spec: TabSpec,
        activate: bool,
    },
    TabSelect {
        tab: String,
    },
    TabRename {
        tab: String,
        title: String,
    },
    TabClose {
        tab: String,
    },
    TabList,
    TerminalSend {
        tab: Option<String>,
        text: String,
        submit: bool,
    },
    TerminalKey {
        tab: Option<String>,
        key: String,
    },
    TerminalRead {
        tab: Option<String>,
        include_scrollback: bool,
        max_lines: usize,
    },
    TerminalInterrupt {
        tab: Option<String>,
    },

    // ----- orchestration ---------------------------------------------------
    TaskCreate {
        spec: TaskSpec,
        activate: bool,
    },
    TaskOrchestrate {
        tasks: Vec<TaskSpec>,
        activate: bool,
    },
    TaskList,
    TaskGet {
        task: String,
        /// The caller is blocked until this task finishes (polled repeatedly).
        waiting: bool,
    },
    TaskSend {
        task: String,
        text: String,
        submit: bool,
        mode: SendMode,
    },
    TaskInterrupt {
        task: String,
    },
    TaskCancel {
        task: String,
        close_tab: bool,
        /// Also cancel every descendant task (default true).
        cascade: bool,
    },
    TaskSetStatus {
        task: String,
        status: TaskStatus,
        note: Option<String>,
    },
    /// Structured completion report submitted by a worker; triggers `verify_cmd`
    /// when configured before finalising the task as `done`.
    TaskComplete {
        task: String,
        summary: String,
        files_changed: Vec<String>,
        verification: Option<String>,
        risks: Vec<String>,
        followups: Vec<String>,
    },
    /// Run (or re-run) a verification command in a task's workspace/worktree.
    TaskVerify {
        task: String,
        command: Option<String>,
    },
    /// Start (or restart) one or all stopped roster agents in an orchestration
    /// room. Only callable by the room's Lead / Manager agent (or an unscoped
    /// user/orchestrator call). `orch_id` defaults to the caller's room.
    OrchestrationStartAgent {
        orch_id: Option<String>,
        agent: Option<String>,
    },
    /// Provider hook event posted to `/hooks/event` (Claude Code, Codex, custom).
    HookEvent {
        task: Option<String>,
        tab: Option<String>,
        event: String,
        message: Option<String>,
        payload: Option<Value>,
    },

    // ----- ACP permissions -------------------------------------------------
    PermissionList {
        pending_only: bool,
    },
    PermissionRespond {
        request_id: String,
        decision: PermissionDecision,
    },

    // ----- agent-to-agent messaging ---------------------------------------
    MessageSend {
        from: Option<String>,
        to: String,
        message: String,
        deliver: bool,
    },
    MessageInbox {
        task: String,
        unread_only: bool,
        mark_read: bool,
    },

    // ----- git worktrees ---------------------------------------------------
    WorktreeCreate {
        repo: Option<String>,
        name: String,
        base: Option<String>,
    },
    WorktreeList {
        repo: Option<String>,
    },
    WorktreeRemove {
        path: String,
        force: bool,
        delete_branch: bool,
    },
    WorktreeMerge {
        path: Option<String>,
        task: Option<String>,
        target_branch: Option<String>,
        squash: bool,
        message: Option<String>,
        remove_after: bool,
    },
    GitDiff {
        path: Option<String>,
        task: Option<String>,
        max_chars: usize,
    },

    // ----- Customizable Action Ribbon (Toolbar) --------------------------
    ToolbarGet {
        scope: Option<String>,
        cwd: Option<String>,
    },
    ToolbarUpsertButton {
        scope: ToolbarScope,
        cwd: Option<String>,
        button: ToolbarButton,
    },
    ToolbarRemoveButton {
        scope: ToolbarScope,
        cwd: Option<String>,
        id: String,
    },
}

/// Optional caller identity attached to a command originating from an MCP
/// request (`/mcp?task=<id>&token=<tok>` or `X-Konsol-*` headers).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerIdentity {
    pub task_id: Option<String>,
    pub tab_id: Option<String>,
    pub token: Option<String>,
    /// True only for authenticated human/operator callers (CLI bridge, UI or
    /// internal app commands). MCP HTTP requests set this only after validating
    /// the session operator token, so an unscoped agent request cannot escalate
    /// to admin by stripping its per-task query string.
    pub operator: bool,
}

/// Envelope carrying a command, caller identity and the channel for its reply.
#[derive(Debug)]
pub struct CommandEnvelope {
    pub caller: CallerIdentity,
    pub command: AppCommand,
    pub reply: oneshot::Sender<CommandResult>,
}

/// Cheap-to-clone handle used by the MCP server to talk to the app loop.
#[derive(Clone)]
pub struct CommandBus {
    tx: mpsc::Sender<CommandEnvelope>,
}

impl CommandBus {
    pub fn new(tx: mpsc::Sender<CommandEnvelope>) -> Self {
        Self { tx }
    }

    /// Create a bus and the receiving end owned by the app loop.
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<CommandEnvelope>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Self::new(tx), rx)
    }

    /// Send a command with no scoped caller identity and await its result.
    pub async fn call(&self, command: AppCommand) -> CommandResult {
        self.call_as(CallerIdentity::default(), command).await
    }

    /// Send a command attributed to a specific MCP caller identity and await its result.
    pub async fn call_as(&self, caller: CallerIdentity, command: AppCommand) -> CommandResult {
        let (reply, reply_rx) = oneshot::channel();
        self.tx
            .send(CommandEnvelope {
                caller,
                command,
                reply,
            })
            .await
            .map_err(|_| CommandError::new("konsol is not running"))?;
        reply_rx
            .await
            .map_err(|_| CommandError::new("konsol dropped the command"))?
    }
}
