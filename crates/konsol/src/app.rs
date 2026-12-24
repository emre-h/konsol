//! Application state, event handling and screen-model construction.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use konsol_acp::{AcpEvent, AcpHandle, AcpMcpServer, AcpPermissionOutcome, AcpSpawnRequest};
use konsol_core::{
    ActionSpec, ActivityEvent, AgentAssignment, AgentColor, AgentMessage, AppCommand, Button,
    CallerIdentity, CommandError, CustomDialog, EffortLevel, Focus, Orchestration, Panel,
    PermissionDecision, PermissionOption, PermissionPolicy, PermissionRequestRecord,
    PermissionStatus, Project, RemoteConnection, RemoteKind, RuntimeKind, Side, TabSpec, Task,
    TaskSpec, TaskStatus, ThemeAccentPreset, Tone, ToolbarButton, ToolbarScope, TranscriptEntry,
    TranscriptKind, VerificationResult, Widget, WidgetBody, WorktreeRecord, clamp_text,
    display_path, expand_tilde,
};
use konsol_term::{SpawnRequest, TerminalEvent, TerminalHandle, encode};
use konsol_ui::Theme;
use konsol_ui::settings::{self, Row};

use crate::color_picker::ColorTarget;
use konsol_ui::model::{
    AcpTranscriptView, AgentView, CenterModel, CommsFilter, DialogStep, FolderEntryView, NavModel,
    NavRemote, NavTask, NewThreadModel, OrchestrationTab, OverlayModel, PanelData, PanelModel,
    PickerItem, PluginItem, ProjectListItem, ScreenModel, TabChip, TextSelection,
    ToolbarScopeOption, UiHits,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui::layout::Position;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use crate::agent_link::{self, AgentKind};
use crate::config::{Config, McpInjectMode};
use crate::features::Feature;
use crate::plugins::{PluginEntry, default_plugins, spawn_plugin_install};
use crate::store::{PersistedState, StateStore};
use crate::text_input;
use crate::usage;

pub fn clock_now() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

/// Internal signals delivered to the app loop (scheduled prompt delivery,
/// async verification gate outcomes).
#[derive(Debug, Clone)]
pub enum AppSignal {
    SendPrompt {
        tab_id: String,
        terminal_id: String,
        text: String,
    },
    PromptBlocked {
        tab_id: String,
        task_id: String,
        reason: String,
    },
    PromptTimedOut {
        tab_id: String,
        task_id: String,
        reason: String,
    },
    TrustAutoConfirmed {
        tab_id: String,
        task_id: Option<String>,
        title: String,
    },
    PluginInstallFinished {
        id: String,
        ok: bool,
        message: String,
    },
    #[cfg_attr(test, allow(dead_code))]
    SystemStats(Box<crate::sysmon::SystemStats>),
    #[cfg_attr(test, allow(dead_code))]
    UsageSnapshot(Box<usage::UsageSnapshot>),
    ShellCwdUpdated {
        tab_id: String,
        cwd: PathBuf,
    },
    ModelsDiscovered {
        agent: String,
        models: Vec<String>,
        source: String,
    },
    VerificationFinished {
        task_id: String,
        command: String,
        passed: bool,
        exit_code: Option<i32>,
        output: String,
        attempts: u32,
        epoch: u64,
        completion_gate: bool,
    },
    /// A background job of [`crate::extras`] ended.
    Then(crate::extras::Callback),
    /// Background part of a `worktree_merge` ended; `id` keys `pending_merges`.
    MergeFinished {
        id: u64,
        result: Result<crate::commands::MergeResult, String>,
    },
}

pub struct TerminalSlot {
    pub id: String,
    pub program_label: String,
    pub agent: Option<String>,
    pub handle: Option<TerminalHandle>,
    pub acp: Option<AcpHandle>,
    pub transcript: konsol_ui::Transcript,
    pub acp_input: String,
    pub acp_input_cursor: usize,
    /// Files entered into the prompt: how it names them, and their paths.
    pub acp_files: Vec<(String, PathBuf)>,
    pub(crate) wheel: crate::wheel::Wheel,
    pub acp_session_id: Option<String>,
    pub task_id: Option<String>,
}

impl TerminalSlot {
    pub fn is_acp(&self) -> bool {
        self.acp.is_some()
    }

    pub fn is_alive(&self) -> bool {
        if let Some(acp) = &self.acp {
            acp.is_alive()
        } else {
            self.handle.as_ref().is_some_and(|h| h.is_alive())
        }
    }

    /// A bare shell would execute any text sent to it, so prose (messages,
    /// notices, orchestration prompts) must not be typed there.
    pub fn is_bare_shell(&self) -> bool {
        self.acp.is_none() && self.handle.as_ref().is_some_and(|h| h.at_shell_prompt())
    }

    pub fn is_busy(&self) -> bool {
        if let Some(acp) = &self.acp {
            acp.is_busy()
        } else {
            self.handle
                .as_ref()
                .is_some_and(|h| h.is_alive() && h.runtime().idle_ms() < 1200)
        }
    }

    pub fn exit_code(&self) -> Option<i32> {
        if let Some(acp) = &self.acp {
            acp.exit_code()
        } else {
            self.handle.as_ref().and_then(|h| h.runtime().exit_code)
        }
    }

    pub fn transcript_text(&self, max_lines: usize) -> String {
        let mut lines = Vec::new();
        for e in self.transcript.iter() {
            let tag = match e.kind {
                TranscriptKind::Prompt => "Prompt",
                TranscriptKind::Thought => "Thought",
                TranscriptKind::Message => "Agent",
                TranscriptKind::ToolCall => "Tool",
                TranscriptKind::ToolResult => "Result",
                TranscriptKind::Permission => "Permission",
                TranscriptKind::System => "System",
                TranscriptKind::Error => "Error",
            };
            let header = match (&e.title, &e.status) {
                (Some(t), Some(s)) => format!("[{tag}: {t} ({s})]"),
                (Some(t), None) => format!("[{tag}: {t}]"),
                (None, Some(s)) => format!("[{tag} ({s})]"),
                (None, None) => format!("[{tag}]"),
            };
            lines.push(header);
            for l in e.text.lines() {
                lines.push(format!("  {l}"));
            }
        }
        let start = lines.len().saturating_sub(max_lines);
        lines[start..].join("\n")
    }
}

pub struct Tab {
    pub id: String,
    pub title: String,
    pub custom_title: bool,
    pub remote: bool,
    /// True when an interactive agent/program inside this shell tab set a non-generic
    /// OSC 0/2 session title (takes precedence over automatic folder-name sync).
    pub agent_title_active: bool,
    pub workspace: PathBuf,
    pub workspace_display: String,
    pub terminal: TerminalSlot,
    pub left: Panel,
    pub right: Panel,
    pub scrollback: usize,
    /// True once the child shell reported its cwd via OSC 7; suppresses the
    /// parent-PID lsof fallback (which conflicts inside subshells/ssh).
    pub cwd_from_osc7: bool,
    /// Project whose "Shells" list has this tab; `None` is General.
    pub project: Option<String>,
    pub run: Option<crate::run_shells::RunShell>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewThreadStep {
    Name,
    Agent,
    Prompt,
}

/// State of the "+ New" orchestration dialog (name -> agent -> prompt/options).
#[derive(Debug, Clone)]
pub struct NewThreadState {
    pub step: NewThreadStep,
    pub name: String,
    pub name_cursor: usize,
    pub agents: Vec<String>,
    pub agent_idx: usize,
    pub prompt: String,
    pub prompt_cursor: usize,
    pub worktree: bool,
    pub worktree_enabled: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameTarget {
    Tab(String),
    Orchestration(String),
    Project(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteTarget {
    Orchestration(String),
    LegacyTask(String),
    Project(String),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BarDrag {
    /// Row of the scrollbar's handle where it was taken.
    Handle(u16),
    /// The grip for programs that scroll by themselves: the row of the mouse
    /// and where the grip was taken.
    Wheel {
        row: u16,
        taken: u16,
        /// Turns of the wheel that the whole way stands for.
        whole: u32,
    },
}

#[derive(Debug, Clone)]
pub enum Overlay {
    Palette(Box<crate::palette::Palette>),
    Color(Box<crate::color_picker::ColorPicker>),
    Form(Box<crate::palette::Form>),
    Update {
        selected: usize,
        opened: Instant,
    },
    Help,
    AgentPicker {
        selected: usize,
        len: usize,
    },
    Rename {
        target: RenameTarget,
        value: String,
        cursor: usize,
    },
    McpInfo,
    NewThread(NewThreadState),
    NewOrchestration {
        step: usize,
        name: String,
        name_cursor: usize,
        goal: String,
        goal_cursor: usize,
        error: Option<String>,
    },
    OrchAddAgent {
        orch_id: String,
        selected: usize,
        agents: Vec<String>,
    },
    OrchRolePicker {
        orch_id: String,
        agent_id: String,
        selected: usize,
        custom_mode: bool,
        custom_field: usize,
        custom_title: String,
        custom_title_cursor: usize,
        custom_instructions: String,
        custom_instructions_cursor: usize,
        error: Option<String>,
    },
    OrchModelPicker {
        orch_id: String,
        agent_id: String,
        agent_name: String,
        selected: usize,
        models: Vec<String>,
        filter: String,
        filter_cursor: usize,
        source: String,
        loading: bool,
        custom_mode: bool,
        custom_value: String,
        custom_value_cursor: usize,
    },
    OrchEffortPicker {
        orch_id: String,
        agent_id: String,
        selected: usize,
    },
    OrchColorPicker {
        orch_id: String,
        agent_id: String,
        selected: usize,
    },
    OrchEditGoal {
        orch_id: String,
        value: String,
        cursor: usize,
    },
    OrchAddGoal {
        orch_id: String,
        value: String,
        cursor: usize,
        edit_index: Option<usize>,
    },
    OrchNextGoal {
        orch_id: String,
        /// 0 = Fresh team + summary, 1 = Keep Lead, 2 = Cancel.
        selected: usize,
    },
    ConfirmDeleteOrchestration {
        target: DeleteTarget,
        confirm_input: String,
        confirm_input_cursor: usize,
        error: Option<String>,
    },
    ConfirmRemoveAgent {
        orch_id: String,
        agent_id: String,
        /// 0 = Remove, 1 = Cancel.
        selected: usize,
    },
    ConfirmDeleteRemote {
        remote_id: String,
        name: String,
        /// 0 = Delete, 1 = Cancel.
        selected: usize,
    },
    Plugins {
        selected: usize,
    },
    Settings {
        selected: usize,
        mcp_port_input: String,
        mcp_port_cursor: usize,
        editing_port: bool,
        error: Option<String>,
    },
    FolderPicker {
        current_dir: PathBuf,
        entries: Vec<crate::projects::FolderEntry>,
        selected: usize,
        show_hidden: bool,
        creating_folder: bool,
        new_folder_name: String,
        new_folder_name_cursor: usize,
        path_input: String,
        path_cursor: usize,
        editing_path: bool,
        error: Option<String>,
    },
    ProjectsList {
        selected: usize,
        filter: String,
        filter_cursor: usize,
    },
    ToolbarScopePicker {
        selected: usize,
        items: Vec<ToolbarScopeChoice>,
    },
    ToolbarEditor {
        editing_id: Option<String>,
        scope: ToolbarScope,
        label: String,
        label_cursor: usize,
        icon_input: String,
        icon_input_cursor: usize,
        command: String,
        command_cursor: usize,
        tone: Tone,
        icon_only: bool,
        active_field: usize,
        /// Original action when editing an existing button; preserved by the
        /// editor instead of converting every button into a RunCommand.
        original_action: Option<ActionSpec>,
        error: Option<String>,
    },
    TaskManager {
        selected: usize,
    },
    ToolbarInfo,
    Usage,
    CustomDialog {
        dialog_id: String,
        origin_tab: Option<String>,
        values: Vec<String>,
        cursors: Vec<usize>,
        active_field: usize,
        error: Option<String>,
    },
    ConfirmDialogCommand {
        dialog_title: String,
        button_label: String,
        action: ActionSpec,
        origin_tab: Option<String>,
        /// 0 = Run once, 1 = Cancel.
        selected: usize,
        /// CustomDialog overlay to restore on cancel.
        restore: Option<Box<Overlay>>,
    },
    RemoteEditor {
        editing_id: Option<String>,
        kind: RemoteKind,
        name: String,
        name_cursor: usize,
        host: String,
        host_cursor: usize,
        user: String,
        user_cursor: usize,
        port: String,
        port_cursor: usize,
        identity_file: String,
        identity_file_cursor: usize,
        /// 0 = Kind, 1 = Name, 2 = Host, 3 = User, 4 = Port, 5 = Identity file.
        active_field: usize,
        error: Option<String>,
    },
    ConfirmQuit {
        /// 0 = OK (close Konsol), 1 = Cancel.
        selected: usize,
        /// Open the tabs again at the next start. `None` when that is off.
        reopen: Option<bool>,
    },
}

/// One selectable Action Bar scope (General or a project) in the scope picker.
#[derive(Debug, Clone)]
pub struct ToolbarScopeChoice {
    pub project_id: Option<String>,
    pub label: String,
    pub detail: String,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct ToolbarDrag {
    pub scope: ToolbarScope,
    pub id: String,
    pub start_col: u16,
    pub moved: bool,
    pub changed: bool,
}

pub struct Toast {
    pub at: String,
    pub message: String,
    pub tone: Tone,
    pub expires: Instant,
}

/// Result of resolving a launch specification.
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub label: String,
    pub agent: Option<String>,
    pub title: String,
    pub startup_delay_ms: u64,
    pub cwd: PathBuf,
    pub runtime: RuntimeKind,
    pub acp_command: Option<String>,
    pub acp_args: Vec<String>,
    pub mcp_inject: McpInjectMode,
    pub ready_pattern: Option<String>,
    pub resume_session_id: Option<String>,
    pub model: Option<String>,
    pub effort: EffortLevel,
    pub role_label: Option<String>,
    /// True for saved Remote SSH/SFTP terminal tabs (keep custom title and
    /// stay open on non-zero exit so connection errors remain readable).
    pub remote: bool,
    /// The task's policy; `None` uses the configured default.
    pub permission_policy: Option<PermissionPolicy>,
    /// Built-in agent whose options and hooks apply.
    pub family: Option<String>,
    pub env: Vec<(String, String)>,
    /// Command to run in the same terminal before the program starts.
    pub setup: Option<String>,
}

/// Actions either finish immediately or are deferred as an [`AppCommand`] so
/// the event loop can await git/PTY work without blocking input handling.
#[allow(clippy::large_enum_variant)]
pub enum PreparedAction {
    Done(Value),
    Deferred(AppCommand),
}

enum OverlayAction {
    Spawn(usize),
    Rename {
        target: RenameTarget,
        value: String,
    },
    StartThread {
        name: String,
        agent: String,
        prompt: String,
        worktree: bool,
    },
    CreateOrchestration {
        name: String,
        goal: String,
    },
    AddOrchAgent {
        orch_id: String,
        agent: String,
    },
    SetOrchRole {
        orch_id: String,
        agent_id: String,
        assignment: AgentAssignment,
    },
    SetOrchModel {
        orch_id: String,
        agent_id: String,
        model: Option<String>,
    },
    RefreshModels {
        agent_name: String,
    },
    SetOrchEffort {
        orch_id: String,
        agent_id: String,
        effort: EffortLevel,
    },
    SetOrchColor {
        orch_id: String,
        agent_id: String,
        color: AgentColor,
    },
    SaveOrchGoal {
        orch_id: String,
        goal: String,
    },
    AddOrchGoal {
        orch_id: String,
        goal: String,
        edit_index: Option<usize>,
    },
    StartNextOrchGoal {
        orch_id: String,
        keep_lead: bool,
    },
    DeleteEntry(DeleteTarget),
    ConfirmRemoveAgent {
        orch_id: String,
        agent_id: String,
    },
    DeleteRemote {
        remote_id: String,
    },
    RunDialogButton {
        dialog_id: String,
        button_index: usize,
        values: Vec<String>,
        origin_tab: Option<String>,
    },
    RunDialogCommandConfirmed {
        action: ActionSpec,
        origin_tab: Option<String>,
    },
    RestoreOverlay(Option<Box<Overlay>>),
    InstallPlugin(usize),
    RefreshPlugins,
    OpenPluginsFromSettings,
    TerminalColors,
    ApplyAccent(String),
    Color(ColorTarget),
    AskThemeReset,
    ToggleMcpServer,
    ApplyMcpPort(u16),
    ToggleAutoMode,
    ToggleSystemStats,
    ToggleUsageButton,
    ToggleFeature(Feature),
    RefreshUsage,
    ChooseProjectFolder(PathBuf),
    SelectProjectById(String),
    SelectToolbarScope(Option<String>),
    OpenFolderPickerFromList,
    SaveToolbarButton {
        editing_id: Option<String>,
        scope: ToolbarScope,
        label: String,
        icon_input: String,
        command: String,
        tone: Tone,
        icon_only: bool,
        original_action: Option<ActionSpec>,
    },
    SaveRemote {
        editing_id: Option<String>,
        kind: RemoteKind,
        name: String,
        host: String,
        user: String,
        port: String,
        identity_file: String,
    },
    ConfirmQuit {
        reopen: Option<bool>,
    },
}

pub(crate) struct BoundedShellOutput {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub output: String,
}

/// Kills a process group when dropped, so neither a timeout nor an aborted
/// verification leaves background children behind.
struct ProcessGroupGuard(Option<u32>);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            let _ = std::process::Command::new("kill")
                .args(["-s", "KILL", "--", &format!("-{pid}")])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

type SharedOutput = Arc<Mutex<Vec<u8>>>;

fn collect_output(
    pipe: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
) -> (SharedOutput, tokio::task::JoinHandle<()>) {
    use tokio::io::AsyncReadExt;
    let shared: SharedOutput = Arc::default();
    let sink = shared.clone();
    let reader = tokio::spawn(async move {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&chunk[..n]);
        }
    });
    (shared, reader)
}

/// Run a shell command in its own process group with a hard timeout. The whole
/// group is killed when the command ends, times out or is aborted. A background
/// child that keeps the output pipes open cannot delay the result.
pub(crate) async fn run_bounded_shell(
    shell: &str,
    command: &str,
    cwd: &Path,
    env: Vec<(String, String)>,
    timeout: Duration,
) -> Result<BoundedShellOutput, String> {
    let mut cmd = tokio::process::Command::new(shell);
    cmd.args(["-c", command])
        .current_dir(cwd)
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn verification command: {e}"))?;
    let _group = ProcessGroupGuard(child.id());
    let (stdout, mut out_reader) = collect_output(child.stdout.take());
    let (stderr, mut err_reader) = collect_output(child.stderr.take());
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => return Err(format!("failed to wait for verification command: {err}")),
        Err(_) => {
            return Ok(BoundedShellOutput {
                passed: false,
                exit_code: None,
                output: format!(
                    "verification command timed out after {}s (process group killed)",
                    timeout.as_secs()
                ),
            });
        }
    };
    // Normally EOF is immediate; only leftover background children delay it.
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        let _ = (&mut out_reader).await;
        let _ = (&mut err_reader).await;
    })
    .await;
    out_reader.abort();
    err_reader.abort();
    let text = |buf: &SharedOutput| {
        String::from_utf8_lossy(&buf.lock().unwrap_or_else(|e| e.into_inner())).into_owned()
    };
    let mut combined = text(&stdout);
    let stderr_text = text(&stderr);
    if !stderr_text.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr_text);
    }
    Ok(BoundedShellOutput {
        passed: status.success(),
        exit_code: status.code(),
        output: combined,
    })
}

/// A terminal is shown as "working" until it was silent for this long.
const SHOWN_BUSY_MS: u64 = 1200;

/// Oldest transcript entries are dropped beyond this number.
const MAX_TRANSCRIPT_ENTRIES: usize = 10_000;

/// Minimum delay before repeating an automatic folder-trust confirmation. A
/// slow CLI buffers early repeats and would feed them to its *next* prompt.
pub(crate) const TRUST_RESEND_INTERVAL: Duration = Duration::from_secs(2);
/// Silence after which a task whose agent reports its turns counts as waiting.
const HOOKED_IDLE_MS: u64 = 120_000;
/// A resumed agent that fails this quickly could not open its old session.
const RESUME_FAILURE_WINDOW: Duration = Duration::from_secs(20);

/// Handle of a running background verification.
pub(crate) struct VerifyJob {
    abort: tokio::task::AbortHandle,
    completion_gate: bool,
}

pub struct App {
    pub cfg: Config,
    pub cwd: PathBuf,
    pub theme: Theme,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub focus: Focus,
    pub zoom: bool,
    /// Action Ribbon edit mode (toggled by the far-right ✎ icon): buttons
    /// become drag-reorderable and a plain click opens the button editor.
    pub toolbar_edit_mode: bool,
    pub toolbar_drag: Option<ToolbarDrag>,
    /// When true the Action Ribbon is pinned to the General (global) scope
    /// even if the active workspace belongs to a project.
    pub toolbar_general: bool,
    /// Explicit project override chosen from the Action Bar scope chip.
    pub toolbar_scope_project: Option<String>,
    /// Left menu collapsed state (toggled by the top-bar ◀/▶ button).
    pub left_collapsed: bool,
    /// Active mouse drag resizing the left menu: (start column, start width).
    pub resizing_left: Option<(u16, u16)>,
    /// The scrollbar is being dragged.
    pub(crate) bar_drag: Option<BarDrag>,
    pub(crate) turns: crate::wheel::Turns,
    pub(crate) updates: crate::updates::Updates,
    pub(crate) copied: Vec<crate::copied::Copied>,
    pub prefix: bool,
    pub overlay: Option<Overlay>,
    pub overlay_scroll: u16,
    /// True when overlay scrolling should follow the focused item; set false
    /// after manual mouse-wheel scrolling in a CustomDialog so the user can
    /// inspect lower content without moving focus first.
    pub overlay_follow_focus: bool,
    pub orchestrations: Vec<Orchestration>,
    pub active_orchestration: Option<String>,
    pub projects: Vec<Project>,
    pub remotes: Vec<RemoteConnection>,
    /// Agent-defined custom dialogs registered over MCP.
    pub custom_dialogs: HashMap<String, CustomDialog>,
    pub active_project: Option<String>,
    pub(crate) editor: crate::editor::Editor,
    pub(crate) tree: crate::files::Tree,
    /// Editor of the last session until it is opened again.
    pub(crate) unopened_editor: Option<crate::editor::SavedEditor>,
    pub project_scroll: HashMap<String, usize>,
    pub global_toolbar: Vec<ToolbarButton>,
    pub orch_selected_agent: HashMap<String, usize>,
    pub orch_selected_field: HashMap<String, usize>,
    pub orch_tab: HashMap<String, OrchestrationTab>,
    pub orch_comms_target: HashMap<String, usize>,
    pub orch_comms_input: HashMap<String, String>,
    pub orch_comms_cursor: HashMap<String, usize>,
    pub orch_comms_composing: HashMap<String, bool>,
    pub orch_comms_filter: HashMap<String, CommsFilter>,
    pub orch_scroll: HashMap<String, usize>,
    /// Short-lived caches to avoid disk I/O on every rendered frame.
    pub canonical_cache: std::cell::RefCell<HashMap<String, String>>,
    pub git_branch_cache: std::cell::RefCell<HashMap<String, (Option<String>, Instant)>>,
    pub git_repo_cache: std::cell::RefCell<HashMap<String, (bool, Instant)>>,
    pub discovered_models: HashMap<String, (Vec<String>, String)>,
    pub discovering_models: HashSet<String>,
    pub last_center_size: (u16, u16),
    pub tasks: Vec<Task>,
    pub worktrees: Vec<WorktreeRecord>,
    pub messages: Vec<AgentMessage>,
    pub activity: Vec<ActivityEvent>,
    pub permissions: Vec<PermissionRequestRecord>,
    pub permission_waiters:
        HashMap<String, (Vec<PermissionOption>, oneshot::Sender<AcpPermissionOutcome>)>,
    pub allowed_always: HashMap<String, HashSet<String>>,
    pub toasts: Vec<Toast>,
    pub(crate) counters: HashMap<String, u64>,
    pub left_width: u16,
    pub right_width: u16,
    pub panel_selected: [Option<String>; 2],
    pub hits: UiHits,
    pub mcp_url: Option<String>,
    /// Actual bound port of the running MCP server (may differ from
    /// `cfg.mcp.port` when the preferred port was busy).
    pub mcp_actual_port: Option<u16>,
    /// Set by Settings when the user changes MCP enabled state or port; the main
    /// event loop drains this, stops the old server, and restarts it on the new port.
    pub pending_mcp_restart: Option<(bool, String, u16)>,
    pub term_tx: UnboundedSender<TerminalEvent>,
    pub acp_tx: UnboundedSender<AcpEvent>,
    pub signal_tx: UnboundedSender<AppSignal>,
    /// Shared live Auto-mode flag so background trust watchers/prompt loops
    /// stop auto-confirming immediately when the user turns Auto mode off.
    pub auto_mode_flag: Arc<AtomicBool>,
    /// Tabs with an active auto-trust watcher (prevents duplicate watchers).
    pub auto_trust_active: Arc<Mutex<HashSet<String>>>,
    pub store: Option<StateStore>,
    pub state_dirty: bool,
    pub task_tokens: HashMap<String, String>,
    /// Live PTY tabs that use Antigravity's shared `mcp_config.json` injection.
    pub antigravity_tabs: HashSet<String>,
    /// Tabs whose agent reports the start of its turns through hooks.
    pub(crate) hook_tabs: HashSet<String>,
    /// Tabs that continue an earlier agent session, with their start time.
    resumed_tabs: HashMap<String, Instant>,
    /// Test hook overriding `~/.gemini/config/mcp_config.json`.
    pub antigravity_mcp_path: Option<PathBuf>,
    pub sys_stats: crate::sysmon::SystemStats,
    pub sys_stats_at: Instant,
    pub sys_stats_pending: bool,
    pub usage_snapshot: usage::UsageSnapshot,
    pub usage_loading: bool,
    pub usage_last_refresh: Option<Instant>,
    /// One-shot handoff summary for a freshly started next run.
    pub orch_previous_summary: HashMap<String, String>,
    pub pending_member_messages: HashMap<String, Vec<String>>,
    pub plugins: Vec<PluginEntry>,
    pub selection: Option<TextSelection>,
    pub selecting_mouse: bool,
    /// Last mouse position while selecting; may be outside the pane.
    drag_pos: Option<(u16, u16)>,
    /// Text of the rows seen while selecting, by content row.
    selected_rows: std::collections::BTreeMap<usize, String>,
    selection_view: String,
    selection_follows_bottom: bool,
    /// The button was pressed inside a terminal app that handles the mouse.
    pty_drag: bool,
    /// Something changed that is not (directly) visible, such as output of a
    /// background tab. Shown with the next tick instead of a frame of its own.
    pub background_dirty: bool,
    /// Whether the last frame showed the active terminal as busy.
    shown_busy: bool,
    /// Transcript position of the last frame: (tab id, width, top, scrollback).
    acp_view: Option<(String, u16, usize, usize)>,
    #[cfg_attr(test, allow(dead_code))]
    pub last_cwd_poll: Instant,
    pub needs_draw: bool,
    /// One-shot request for a full synchronized redraw (Ctrl+B L).
    pub needs_full_redraw: bool,
    pub should_quit: bool,
    /// The user does not want the open tabs back at the next start.
    pub(crate) forget_tabs: bool,
    pub pending_commands: Vec<AppCommand>,
    pub ready_queued_tasks: Vec<String>,
    /// Running verification per task id.
    pub(crate) verify_jobs: HashMap<String, VerifyJob>,
    /// Reply channel of the MCP command being executed, taken by commands that
    /// finish in the background instead of blocking the event loop.
    pub(crate) deferred_reply: Option<oneshot::Sender<konsol_core::CommandResult>>,
    pub(crate) pending_merges: HashMap<u64, crate::commands::PendingMerge>,
    /// Tasks blocked in `task_wait` / `delegate_task { wait: true }`, with the
    /// time of their last poll.
    pub(crate) blocked_waiters: HashMap<String, Instant>,
    pub(crate) finished_merges: Vec<(u64, Result<crate::commands::MergeResult, String>)>,
    pub(crate) merge_seq: u64,
    /// False while another window has the keyboard.
    pub window_focused: bool,
    /// Tabs whose agent waits for the user.
    pub(crate) attention: HashMap<String, crate::attention::Attention>,
    /// Tabs without a task whose agent reported that it works.
    pub(crate) busy_tabs: HashSet<String>,
    /// Task status at the last tick, to notice changes.
    pub(crate) seen_status: HashMap<String, TaskStatus>,
    /// Notifications collected since the last tick.
    pub(crate) alerts: Vec<crate::attention::Alert>,
    pub(crate) sent_alerts: Vec<crate::attention::Alert>,
    pub(crate) awake: crate::awake::Awake,
    #[cfg(unix)]
    pub(crate) keeper: Option<konsol_term::keeper::Keeper>,
    /// Colors of the terminal around Konsol.
    pub(crate) depth: konsol_ui::depth::ColorDepth,
    /// The theme shows a color that is not saved.
    pub(crate) color_preview: bool,
    pub(crate) find: Option<crate::find::Find>,
    pub(crate) project_env: crate::manage::ProjectEnv,
    pub(crate) project_env_path: Option<PathBuf>,
    pub(crate) env_written: crate::shared::Shared,
    /// Number of the last list filled in the background.
    pub(crate) list_request: u64,
    /// Folders without checkpoints for a while, after one failed.
    pub(crate) checkpoint_pause: HashMap<PathBuf, Instant>,
    pub(crate) schedules: Vec<crate::schedules::Schedule>,
    pub(crate) schedules_path: Option<PathBuf>,
    pub(crate) schedules_checked: Instant,
    /// Tabs whose setup command still runs, with the file that marks its end.
    pub(crate) setup_tabs: HashMap<String, PathBuf>,
}

impl App {
    pub fn new(
        cfg: Config,
        cwd: PathBuf,
        mcp_url: Option<String>,
        term_tx: UnboundedSender<TerminalEvent>,
        acp_tx: UnboundedSender<AcpEvent>,
        signal_tx: UnboundedSender<AppSignal>,
    ) -> Self {
        let left_width = cfg.ui.left_width.clamp(16, 44);
        let right_width = cfg.ui.right_width.clamp(16, 44);
        let theme = Theme::with_colors(&cfg.ui.accent, &cfg.ui.nav_color, &cfg.ui.bg_color);
        let auto_mode_flag = Arc::new(AtomicBool::new(cfg.auto_mode));
        Self {
            cfg,
            cwd,
            theme,
            tabs: Vec::new(),
            active: 0,
            focus: Focus::Center,
            zoom: false,
            toolbar_edit_mode: false,
            toolbar_drag: None,
            toolbar_general: false,
            toolbar_scope_project: None,
            left_collapsed: false,
            resizing_left: None,
            bar_drag: None,
            turns: Default::default(),
            updates: Default::default(),
            copied: Vec::new(),
            prefix: false,
            overlay: None,
            overlay_scroll: 0,
            overlay_follow_focus: true,
            orchestrations: Vec::new(),
            active_orchestration: None,
            projects: Vec::new(),
            remotes: Vec::new(),
            custom_dialogs: HashMap::new(),
            active_project: None,
            editor: Default::default(),
            tree: Default::default(),
            unopened_editor: None,
            project_scroll: HashMap::new(),
            global_toolbar: Vec::new(),
            orch_selected_agent: HashMap::new(),
            orch_selected_field: HashMap::new(),
            orch_tab: HashMap::new(),
            orch_comms_target: HashMap::new(),
            orch_comms_input: HashMap::new(),
            orch_comms_cursor: HashMap::new(),
            orch_comms_composing: HashMap::new(),
            orch_comms_filter: HashMap::new(),
            orch_scroll: HashMap::new(),
            canonical_cache: std::cell::RefCell::new(HashMap::new()),
            git_branch_cache: std::cell::RefCell::new(HashMap::new()),
            git_repo_cache: std::cell::RefCell::new(HashMap::new()),
            discovered_models: HashMap::new(),
            discovering_models: HashSet::new(),
            last_center_size: (40, 100),
            tasks: Vec::new(),
            worktrees: Vec::new(),
            messages: Vec::new(),
            activity: Vec::new(),
            permissions: Vec::new(),
            permission_waiters: HashMap::new(),
            allowed_always: HashMap::new(),
            toasts: Vec::new(),
            counters: HashMap::new(),
            left_width,
            right_width,
            panel_selected: [None, None],
            hits: UiHits::default(),
            mcp_url,
            mcp_actual_port: None,
            pending_mcp_restart: None,
            term_tx,
            acp_tx,
            signal_tx,
            auto_mode_flag,
            auto_trust_active: Arc::new(Mutex::new(HashSet::new())),
            store: None,
            state_dirty: false,
            task_tokens: HashMap::new(),
            antigravity_tabs: HashSet::new(),
            hook_tabs: HashSet::new(),
            resumed_tabs: HashMap::new(),
            antigravity_mcp_path: None,
            sys_stats: crate::sysmon::SystemStats::default(),
            sys_stats_at: Instant::now()
                .checked_sub(Duration::from_secs(5))
                .unwrap_or_else(Instant::now),
            sys_stats_pending: false,
            usage_snapshot: usage::UsageSnapshot::default(),
            usage_loading: false,
            usage_last_refresh: None,
            orch_previous_summary: HashMap::new(),
            pending_member_messages: HashMap::new(),
            plugins: default_plugins(),
            selection: None,
            selecting_mouse: false,
            drag_pos: None,
            selected_rows: Default::default(),
            selection_view: String::new(),
            selection_follows_bottom: false,
            pty_drag: false,
            background_dirty: false,
            shown_busy: false,
            acp_view: None,
            last_cwd_poll: Instant::now(),
            needs_draw: true,
            needs_full_redraw: false,
            should_quit: false,
            forget_tabs: false,
            pending_commands: Vec::new(),
            ready_queued_tasks: Vec::new(),
            verify_jobs: HashMap::new(),
            deferred_reply: None,
            pending_merges: HashMap::new(),
            blocked_waiters: HashMap::new(),
            finished_merges: Vec::new(),
            merge_seq: 0,
            window_focused: true,
            attention: HashMap::new(),
            busy_tabs: HashSet::new(),
            seen_status: HashMap::new(),
            alerts: Vec::new(),
            sent_alerts: Vec::new(),
            awake: Default::default(),
            setup_tabs: HashMap::new(),
            #[cfg(unix)]
            keeper: None,
            depth: konsol_ui::depth::ColorDepth::True,
            color_preview: false,
            find: None,
            project_env: Default::default(),
            project_env_path: None,
            env_written: Default::default(),
            list_request: 0,
            checkpoint_pause: HashMap::new(),
            schedules: Vec::new(),
            schedules_path: None,
            schedules_checked: Instant::now(),
        }
    }

    pub fn attach_store(&mut self, store: StateStore) {
        self.store = Some(store);
    }

    /// Returns the tabs that were open, for [`App::restore_tabs`].
    pub fn restore_persisted_state(&mut self) -> Vec<crate::extras::SavedTab> {
        let mut open_tabs = Vec::new();
        let mut saved_editor = crate::editor::SavedEditor::default();
        let Some(store) = self.store.clone() else {
            return open_tabs;
        };
        match store.load_snapshot() {
            Ok(Some(state)) => {
                for (k, v) in state.counters {
                    let entry = self.counters.entry(k).or_insert(0);
                    if v > *entry {
                        *entry = v;
                    }
                }
                if self.cfg.persist_state {
                    self.tasks = state.tasks;
                    self.worktrees = state.worktrees;
                    self.messages = state.messages;
                    self.activity = state.activity;
                    self.permissions = state.permissions;
                    open_tabs = state.open_tabs;
                    saved_editor = state.editor;
                }
                self.orchestrations = state.orchestrations;
                self.projects = state.projects;
                self.remotes = state.remotes;
                self.custom_dialogs = state
                    .custom_dialogs
                    .into_iter()
                    .map(|d| (d.id.clone(), d))
                    .collect();
                self.global_toolbar = state.global_toolbar;
                self.reconcile_orchestrations();
                self.sync_projects_from_orchestrations();
                if !self.orchestrations.is_empty() {
                    self.log_activity(
                        "orchestration",
                        format!(
                            "Loaded {} orchestration(s) from {}",
                            self.orchestrations.len(),
                            display_path(store.orchestrations_dir())
                        ),
                        Tone::Info,
                        None,
                        None,
                    );
                }
                if self.cfg.persist_state && !self.tasks.is_empty() {
                    self.log_activity(
                        "state",
                        format!(
                            "Restored {} task(s) from previous session",
                            self.tasks.len()
                        ),
                        Tone::Info,
                        None,
                        None,
                    );
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("could not restore state snapshot: {err:#}");
                store.set_aside_snapshot();
            }
        }
        // The tabs are not open yet, but they are known.
        let mut loaded = self.state_to_save();
        loaded.open_tabs.clone_from(&open_tabs);
        loaded.editor = saved_editor.clone();
        store.note_loaded(&loaded);
        self.unopened_editor = Some(saved_editor);
        open_tabs
    }

    /// Mark state dirty for debounced persistence (flushed on the next 250ms
    /// tick and immediately on shutdown) and append the structured event log
    /// if provided. Avoids double-writing orchestration files on every tick.
    pub fn persist_state(&mut self, event_kind: Option<&str>, payload: Option<Value>) {
        self.state_dirty = true;
        if let Some(store) = &self.store
            && self.cfg.persist_state
            && let Some(kind) = event_kind
        {
            let _ = store.append_event(kind, payload.unwrap_or(Value::Null));
        }
    }

    /// Flush all orchestration files and `state.json` atomically right now
    /// (writing each orchestration file exactly once).
    pub fn persist_state_now(&mut self, event_kind: Option<&str>, payload: Option<Value>) {
        self.state_dirty = false;
        let Some(store) = &self.store else {
            return;
        };
        for orch in &self.orchestrations {
            if let Err(err) = store.save_orchestration(orch) {
                tracing::warn!("failed to save orchestration {}: {err:#}", orch.id);
            }
        }
        if !self.cfg.persist_state {
            return;
        }
        let snap = self.state_to_save();
        if let Err(err) = store.save_snapshot_only(&snap) {
            tracing::warn!("failed to save state snapshot: {err:#}");
        }
        if let Some(kind) = event_kind {
            let _ = store.append_event(kind, payload.unwrap_or(Value::Null));
        }
    }

    fn state_to_save(&self) -> PersistedState {
        PersistedState {
            version: PersistedState::CURRENT_VERSION,
            saved_at: chrono::Local::now().to_rfc3339(),
            counters: self.counters.clone(),
            tasks: self.tasks.clone(),
            worktrees: self.worktrees.clone(),
            messages: self.messages.clone(),
            activity: self.activity.clone(),
            permissions: self.permissions.clone(),
            orchestrations: self.orchestrations.clone(),
            projects: self.projects.clone(),
            remotes: self.remotes.clone(),
            custom_dialogs: self.custom_dialogs.values().cloned().collect(),
            global_toolbar: self.global_toolbar.clone(),
            open_tabs: if self.forget_tabs {
                Vec::new()
            } else {
                self.saved_tabs()
            },
            editor: self.saved_editor(),
        }
    }

    /// Allocate (or fetch) the per-task authentication token for `task_id`.
    pub fn ensure_task_token(&mut self, task_id: &str) -> String {
        if let Some(existing) = self.task_tokens.get(task_id) {
            return existing.clone();
        }
        let token = crate::store::random_token();
        self.task_tokens.insert(task_id.to_string(), token.clone());
        token
    }

    /// Build a per-task / per-tab MCP endpoint URL with an authenticated
    /// per-task token so agents get verified caller identity.
    pub fn mcp_url_for(&self, task_id: Option<&str>, tab_id: Option<&str>) -> Option<String> {
        let base = self.mcp_url.as_ref()?;
        let mut params = Vec::new();
        if let Some(t) = task_id {
            params.push(format!("task={t}"));
            if let Some(tok) = self.task_tokens.get(t) {
                params.push(format!("token={tok}"));
            }
        }
        if let Some(tab) = tab_id {
            params.push(format!("tab={tab}"));
        }
        if params.is_empty() {
            Some(base.clone())
        } else {
            let sep = if base.contains('?') { '&' } else { '?' };
            Some(format!("{base}{sep}{}", params.join("&")))
        }
    }

    /// Build the provider webhook URL (`/hooks/event`) bound to a task/tab.
    pub fn hook_url_for(&self, task_id: Option<&str>, tab_id: Option<&str>) -> Option<String> {
        let base = self.mcp_url.as_ref()?;
        let hook_base = if let Some(prefix) = base.strip_suffix("/mcp") {
            format!("{prefix}/hooks/event")
        } else {
            format!("{base}/hooks/event")
        };
        let mut params = Vec::new();
        if let Some(t) = task_id {
            params.push(format!("task={t}"));
            if let Some(tok) = self.task_tokens.get(t) {
                params.push(format!("token={tok}"));
            }
        }
        if let Some(tab) = tab_id {
            params.push(format!("tab={tab}"));
        }
        if params.is_empty() {
            Some(hook_base)
        } else {
            Some(format!("{hook_base}?{}", params.join("&")))
        }
    }

    pub fn next_id(&mut self, prefix: &str) -> String {
        let counter = self.counters.entry(prefix.to_string()).or_insert(0);
        *counter = match &self.store {
            Some(store) => store.next_number(prefix, *counter),
            None => *counter + 1,
        };
        format!("{prefix}-{}", *counter)
    }

    // ------------------------------------------------------------------
    // Small helpers
    // ------------------------------------------------------------------

    pub fn toast(&mut self, message: impl Into<String>, tone: Tone) {
        self.toasts.push(Toast {
            at: clock_now(),
            message: message.into(),
            tone,
            expires: Instant::now() + Duration::from_secs(4),
        });
        if self.toasts.len() > 4 {
            let excess = self.toasts.len() - 4;
            self.toasts.drain(0..excess);
        }
    }

    pub fn log_activity(
        &mut self,
        kind: &str,
        message: impl Into<String>,
        tone: Tone,
        tab_id: Option<String>,
        task_id: Option<String>,
    ) {
        self.activity.push(ActivityEvent {
            at: clock_now(),
            kind: kind.to_string(),
            message: message.into(),
            tone,
            tab_id,
            task_id,
        });
        if self.activity.len() > 200 {
            let excess = self.activity.len() - 200;
            self.activity.drain(0..excess);
        }
    }

    /// Validate and normalize a widget, assigning missing widget/action ids.
    pub fn normalize_widget(&mut self, mut widget: Widget) -> Result<Widget, String> {
        let mut w_counter = self.counters.get("w").copied().unwrap_or(0);
        let mut a_counter = self.counters.get("act").copied().unwrap_or(0);
        let result = widget.normalize(
            &mut || {
                w_counter += 1;
                format!("w-{w_counter}")
            },
            &mut || {
                a_counter += 1;
                format!("act-{a_counter}")
            },
        );
        self.counters.insert("w".to_string(), w_counter);
        self.counters.insert("act".to_string(), a_counter);
        result.map(|_| widget)
    }

    /// Names of agent presets with `shell` first, then the rest sorted.
    pub fn agent_names_ordered(&self) -> Vec<String> {
        let mut names = Vec::new();
        if self.cfg.agents.contains_key("shell") {
            names.push("shell".to_string());
        }
        for name in self.cfg.agents.keys() {
            if name != "shell" {
                names.push(name.clone());
            }
        }
        names
    }

    pub(crate) fn program_available(&self, program: &str) -> bool {
        let program = program.trim();
        if program.is_empty() {
            return true;
        }
        if program.contains('/') {
            return Path::new(program).is_file();
        }
        std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
            .unwrap_or(false)
    }

    pub(crate) fn resolve_agent_command(&self, agent_name: &str, configured_cmd: &str) -> String {
        if self.program_available(configured_cmd) {
            return configured_cmd.to_string();
        }
        if agent_name.eq_ignore_ascii_case("antigravity") {
            if configured_cmd == "antigravity" && self.program_available("agy") {
                return "agy".to_string();
            }
            if configured_cmd == "agy" && self.program_available("antigravity") {
                return "antigravity".to_string();
            }
        }
        configured_cmd.to_string()
    }

    /// (name, command label, description, available on PATH)
    pub fn picker_entries(&self) -> Vec<(String, String, String, bool)> {
        self.agent_names_ordered()
            .into_iter()
            .map(|name| match self.cfg.agents.get(&name) {
                Some(agent) if agent.is_shell_like() => {
                    (name, "$SHELL".to_string(), agent.description.clone(), true)
                }
                Some(agent) => {
                    let resolved = self.resolve_agent_command(&name, &agent.command);
                    let avail = self.program_available(&resolved);
                    (name, resolved, agent.description.clone(), avail)
                }
                None => (name, String::new(), String::new(), false),
            })
            .collect()
    }

    pub(crate) fn default_panels(&mut self) -> (Panel, Panel) {
        // The left panel hosts global navigation (Shells + Orchestration) plus
        // custom MCP widgets. The right panel starts empty (Activity removed) so
        // terminals get full width; it only renders when MCP widgets or pending
        // ACP approval widgets are added to it.
        (Panel::new(""), Panel::new(""))
    }

    /// Agent presets offered by the orchestration dialog: the plain shell is
    /// excluded because shells are opened from the Shells section instead.
    pub fn orchestration_agents(&self) -> Vec<String> {
        let agents: Vec<String> = self
            .agent_names_ordered()
            .into_iter()
            .filter(|name| {
                self.cfg
                    .agents
                    .get(name)
                    .is_none_or(|agent| !agent.is_shell_like())
            })
            .collect();
        if agents.is_empty() {
            self.agent_names_ordered()
        } else {
            agents
        }
    }

    /// Effective runtime permission policy: in Auto mode every non-ReadOnly
    /// policy is treated as AutoAll so agents run without approval prompts.
    /// ReadOnly tasks stay read-only.
    pub fn effective_permission_policy(&self, policy: PermissionPolicy) -> PermissionPolicy {
        if self.cfg.auto_mode && policy != PermissionPolicy::ReadOnly {
            PermissionPolicy::AutoAll
        } else {
            policy
        }
    }

    fn antigravity_mcp_config_path(&self) -> Option<PathBuf> {
        if let Some(path) = &self.antigravity_mcp_path {
            return Some(path.clone());
        }
        #[cfg(not(test))]
        {
            dirs::home_dir().map(|home| home.join(".gemini").join("config").join("mcp_config.json"))
        }
        #[cfg(test)]
        {
            None
        }
    }

    /// Reconcile Antigravity's single shared `mcp_config.json` with currently
    /// live Antigravity PTY tabs: refresh the URL after an MCP restart, restore
    /// the previous live tab when one closes, and remove stale/dead entries when
    /// no live Antigravity tab remains.
    pub fn sync_antigravity_mcp_config(&mut self) {
        let Some(path) = self.antigravity_mcp_config_path() else {
            return;
        };
        let live: Vec<(String, String)> = self
            .tabs
            .iter()
            .filter(|t| self.antigravity_tabs.contains(&t.id) && t.terminal.is_alive())
            .filter_map(|t| {
                self.mcp_url_for(t.terminal.task_id.as_deref(), Some(&t.id))
                    .map(|url| (t.id.clone(), url))
            })
            .collect();
        if let Some((_, url)) = live.last() {
            let _ = crate::models::upsert_antigravity_mcp_config(&path, url);
            if live.len() > 1 {
                tracing::warn!(
                    "{} live Antigravity PTY tabs share {}; the latest tab owns the MCP identity — use ACP runtime for isolated concurrent sessions",
                    live.len(),
                    path.display()
                );
            }
        } else {
            let _ = crate::models::remove_antigravity_mcp_config(&path);
        }
        let live_ids: HashSet<String> = live.into_iter().map(|(id, _)| id).collect();
        self.antigravity_tabs.retain(|id| live_ids.contains(id));
    }

    pub fn in_git_repo(&self, path: &Path) -> bool {
        const TTL: Duration = Duration::from_secs(5);
        let key = path.to_string_lossy().into_owned();
        if let Some((val, at)) = self.git_repo_cache.borrow().get(&key)
            && at.elapsed() < TTL
        {
            return *val;
        }
        let val = path
            .ancestors()
            .any(|ancestor| ancestor.join(".git").exists());
        self.git_repo_cache
            .borrow_mut()
            .insert(key, (val, Instant::now()));
        val
    }

    fn active_workspace(&self) -> PathBuf {
        if let Some(pid) = &self.active_project
            && let Some(proj) = self.projects.iter().find(|p| &p.id == pid)
        {
            return PathBuf::from(&proj.path);
        }
        if let Some(oid) = &self.active_orchestration
            && let Some(orch) = self.orchestrations.iter().find(|o| &o.id == oid)
        {
            return PathBuf::from(&orch.cwd);
        }
        if self.editor_in_front()
            && let Some(file) = self.editor.files.get(self.editor.at)
        {
            let project = self
                .projects
                .iter()
                .filter(|p| file.path.starts_with(&p.path))
                .max_by_key(|p| p.path.len());
            let folder = file.path.parent().map(Path::to_path_buf);
            return project
                .map(|p| PathBuf::from(&p.path))
                .or(folder)
                .unwrap_or_else(|| self.cwd.clone());
        }
        self.tabs
            .get(self.active)
            .map(|tab| tab.workspace.clone())
            .unwrap_or_else(|| self.cwd.clone())
    }

    pub fn active_workspace_dir(&self) -> PathBuf {
        self.active_workspace()
    }

    pub fn open_new_thread(&mut self) {
        let agents = self.orchestration_agents();
        if agents.is_empty() {
            self.toast("No agent presets configured", Tone::Warning);
            return;
        }
        let agent_idx = agents
            .iter()
            .position(|name| name == &self.cfg.default_agent)
            .unwrap_or(0);
        let workspace = self.active_workspace();
        let worktree_enabled = self.in_git_repo(&workspace);
        self.overlay = Some(Overlay::NewThread(NewThreadState {
            step: NewThreadStep::Name,
            name: String::new(),
            name_cursor: 0,
            agents,
            agent_idx,
            prompt: String::new(),
            prompt_cursor: 0,
            worktree: worktree_enabled,
            worktree_enabled,
            error: None,
        }));
    }

    fn start_new_thread(&mut self, name: String, agent: String, prompt: String, worktree: bool) {
        self.overlay = None;
        let prompt = prompt.trim().to_string();
        let spec = TaskSpec {
            title: name,
            prompt: if prompt.is_empty() {
                None
            } else {
                Some(prompt)
            },
            agent: Some(agent),
            command: None,
            cwd: None,
            worktree,
            base: None,
            activate: Some(true),
            parent: None,
            ..Default::default()
        };
        self.pending_commands.push(AppCommand::TaskCreate {
            spec,
            activate: true,
        });
        self.focus = Focus::Center;
    }

    /// Tasks ordered as a depth-first tree rooted at tasks without a parent.
    /// Returns (task index, depth). Delegated children appear under their
    /// parent; orphans (unknown parent) are treated as roots.
    pub fn task_tree_order(&self) -> Vec<(usize, usize)> {
        fn visit(
            tasks: &[Task],
            idx: usize,
            depth: usize,
            out: &mut Vec<(usize, usize)>,
            guard: &mut usize,
        ) {
            if *guard == 0 {
                return;
            }
            *guard -= 1;
            out.push((idx, depth));
            let id = tasks[idx].id.clone();
            for (ci, child) in tasks.iter().enumerate() {
                if child.parent_id.as_deref() == Some(id.as_str()) {
                    visit(tasks, ci, depth + 1, out, guard);
                }
            }
        }
        let valid_ids: Vec<&str> = self.tasks.iter().map(|t| t.id.as_str()).collect();
        let mut out = Vec::new();
        let mut guard = self.tasks.len() * 4 + 8;
        for (i, task) in self.tasks.iter().enumerate() {
            let has_known_parent = task
                .parent_id
                .as_deref()
                .is_some_and(|parent| valid_ids.contains(&parent) && parent != task.id.as_str());
            if !has_known_parent {
                visit(&self.tasks, i, 0, &mut out, &mut guard);
            }
        }
        // Safety net for cycles: append anything not visited yet.
        if out.len() < self.tasks.len() {
            for i in 0..self.tasks.len() {
                if !out.iter().any(|(idx, _)| *idx == i) {
                    out.push((i, 0));
                }
            }
        }
        out
    }

    // ------------------------------------------------------------------
    // Resolution helpers
    // ------------------------------------------------------------------

    pub fn resolve_tab(&self, reference: Option<&str>) -> Result<usize, CommandError> {
        match reference {
            None => {
                if self.tabs.is_empty() {
                    Err(CommandError::new("no tabs are open"))
                } else {
                    Ok(self.active)
                }
            }
            Some(raw) => {
                let raw = raw.trim();
                if let Some(idx) = self.tabs.iter().position(|t| t.id == raw) {
                    return Ok(idx);
                }
                if let Some(idx) = self.tabs.iter().position(|t| t.title == raw) {
                    return Ok(idx);
                }
                if let Ok(n) = raw.parse::<usize>()
                    && n >= 1
                    && n <= self.tabs.len()
                {
                    return Ok(n - 1);
                }
                Err(CommandError::new(format!(
                    "tab '{raw}' not found (use a tab id like 'tab-1', an exact title, or a 1-based index)"
                )))
            }
        }
    }

    pub fn resolve_task(&self, reference: &str) -> Result<usize, CommandError> {
        let raw = reference.trim();
        if let Some(idx) = self.tasks.iter().position(|t| t.id == raw) {
            return Ok(idx);
        }
        let matches: Vec<usize> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.title == raw)
            .map(|(i, _)| i)
            .collect();
        match matches.len() {
            1 => Ok(matches[0]),
            0 => Err(CommandError::new(format!("task '{raw}' not found"))),
            _ => Err(CommandError::new(format!(
                "task title '{raw}' is ambiguous; use the task id instead"
            ))),
        }
    }

    pub fn resolve_cwd(&self, input: Option<&str>) -> Result<PathBuf, CommandError> {
        // Prefer the active Project/Orchestration workspace; fall back to the
        // active tab or launch directory.
        let base = self.active_workspace();
        let path = match input {
            None => base,
            Some(raw) => {
                let raw = raw.trim();
                if raw.is_empty() {
                    base
                } else {
                    let expanded = expand_tilde(raw);
                    if expanded.is_absolute() {
                        expanded
                    } else {
                        base.join(expanded)
                    }
                }
            }
        };
        if !path.exists() {
            return Err(CommandError::new(format!(
                "directory does not exist: {}",
                path.display()
            )));
        }
        if !path.is_dir() {
            return Err(CommandError::new(format!(
                "not a directory: {}",
                path.display()
            )));
        }
        Ok(path)
    }

    pub fn resolve_launch(&self, spec: &TabSpec) -> Result<Launch, CommandError> {
        if spec.command.is_some() && spec.agent.is_some() {
            return Err(CommandError::new(
                "provide either `command` or `agent`, not both",
            ));
        }
        let cwd = self.resolve_cwd(spec.cwd.as_deref())?;
        let title_override = spec
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(command) = spec.command.as_deref() {
            let command = command.trim();
            if command.is_empty() {
                return Err(CommandError::new("command must not be empty"));
            }
            let first = command.split_whitespace().next().unwrap_or("command");
            let first = first.trim_matches(|c| c == '"' || c == '\'' || c == ';');
            let label = first.rsplit('/').next().unwrap_or(first).to_string();
            return Ok(Launch {
                program: self.cfg.shell(),
                args: vec!["-c".to_string(), command.to_string()],
                label: label.clone(),
                agent: None,
                title: title_override.unwrap_or_else(|| label.clone()),
                startup_delay_ms: 0,
                cwd,
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: Vec::new(),
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                resume_session_id: None,
                model: None,
                effort: EffortLevel::Default,
                role_label: None,
                remote: false,
                permission_policy: None,
                family: None,
                env: Vec::new(),
                setup: None,
            });
        }
        let agent_name = spec.agent.as_deref().unwrap_or("shell");
        self.launch_for_agent(agent_name, title_override, cwd, Some(RuntimeKind::Pty))
    }

    pub fn launch_for_agent(
        &self,
        agent_name: &str,
        title_override: Option<String>,
        cwd: PathBuf,
        runtime_override: Option<RuntimeKind>,
    ) -> Result<Launch, CommandError> {
        let preset = match self.cfg.agents.get(agent_name) {
            Some(preset) => preset,
            None if agent_name == "shell" => {
                return Ok(Launch {
                    program: self.cfg.shell(),
                    args: Vec::new(),
                    label: "shell".to_string(),
                    agent: Some("shell".to_string()),
                    title: title_override.unwrap_or_else(|| folder_title_for_cwd(&cwd)),
                    startup_delay_ms: 0,
                    cwd,
                    runtime: RuntimeKind::Pty,
                    acp_command: None,
                    acp_args: Vec::new(),
                    mcp_inject: McpInjectMode::None,
                    ready_pattern: None,
                    resume_session_id: None,
                    model: None,
                    effort: EffortLevel::Default,
                    role_label: None,
                    remote: false,
                    permission_policy: None,
                    family: None,
                    env: Vec::new(),
                    setup: None,
                });
            }
            None => {
                return Err(CommandError::new(format!(
                    "unknown agent preset '{agent_name}'. Available: {}",
                    self.agent_names_ordered().join(", ")
                )));
            }
        };
        let title = title_override.unwrap_or_else(|| {
            if agent_name == "shell" || preset.is_shell_like() {
                folder_title_for_cwd(&cwd)
            } else {
                agent_name.to_string()
            }
        });
        if preset.is_shell_like() {
            return Ok(Launch {
                program: self.cfg.shell(),
                args: preset.args.clone(),
                label: "shell".to_string(),
                agent: Some(agent_name.to_string()),
                title,
                startup_delay_ms: preset.startup_delay_ms,
                cwd,
                runtime: RuntimeKind::Pty,
                acp_command: None,
                acp_args: Vec::new(),
                mcp_inject: McpInjectMode::None,
                ready_pattern: None,
                resume_session_id: None,
                model: None,
                effort: EffortLevel::Default,
                role_label: None,
                remote: false,
                permission_policy: None,
                family: None,
                env: Vec::new(),
                setup: None,
            });
        }
        let requested_runtime = runtime_override.unwrap_or(match preset.runtime {
            RuntimeKind::Auto => self.cfg.default_runtime,
            other => other,
        });
        let acp_available = preset
            .acp_command
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .is_some_and(|c| self.program_available(c));
        let effective_runtime = match requested_runtime {
            RuntimeKind::Acp => {
                if preset
                    .acp_command
                    .as_deref()
                    .is_none_or(|c| c.trim().is_empty())
                {
                    return Err(CommandError::new(format!(
                        "agent '{agent_name}' has no acp_command configured in config.toml"
                    )));
                }
                RuntimeKind::Acp
            }
            RuntimeKind::Pty => RuntimeKind::Pty,
            RuntimeKind::Auto => {
                if acp_available {
                    RuntimeKind::Acp
                } else {
                    RuntimeKind::Pty
                }
            }
        };
        let resolved_program =
            self.resolve_agent_command(self.agent_family(agent_name), &preset.command);
        Ok(Launch {
            program: resolved_program,
            args: preset.args.clone(),
            label: if effective_runtime == RuntimeKind::Acp {
                format!("{agent_name} [acp]")
            } else {
                agent_name.to_string()
            },
            agent: Some(agent_name.to_string()),
            title,
            startup_delay_ms: preset.startup_delay_ms,
            cwd,
            runtime: effective_runtime,
            acp_command: preset.acp_command.clone(),
            acp_args: preset.acp_args.clone(),
            mcp_inject: preset.mcp_inject,
            ready_pattern: preset.ready_pattern.clone(),
            resume_session_id: None,
            model: None,
            effort: EffortLevel::Default,
            role_label: None,
            remote: false,
            permission_policy: None,
            family: Some(self.agent_family(agent_name).to_string()),
            env: preset
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            setup: None,
        })
    }

    // ------------------------------------------------------------------
    // Tabs
    // ------------------------------------------------------------------

    pub fn open_initial(&mut self, initial: Option<(String, Vec<String>)>) {
        let launch = match initial {
            Some((program, args)) => {
                let label = program.rsplit('/').next().unwrap_or(&program).to_string();
                Launch {
                    program,
                    args,
                    label: label.clone(),
                    agent: None,
                    title: label,
                    startup_delay_ms: 0,
                    cwd: self.cwd.clone(),
                    runtime: RuntimeKind::Pty,
                    acp_command: None,
                    acp_args: Vec::new(),
                    mcp_inject: McpInjectMode::None,
                    ready_pattern: None,
                    resume_session_id: None,
                    model: None,
                    effort: EffortLevel::Default,
                    role_label: None,
                    remote: false,
                    permission_policy: None,
                    family: None,
                    env: Vec::new(),
                    setup: None,
                }
            }
            None => {
                let spec = TabSpec {
                    title: None,
                    command: None,
                    agent: None,
                    cwd: None,
                };
                match self.resolve_launch(&spec) {
                    Ok(launch) => launch,
                    Err(err) => {
                        self.toast(err.to_string(), Tone::Danger);
                        return;
                    }
                }
            }
        };
        if let Err(err) = self.create_tab(launch, true, None) {
            self.toast(err.to_string(), Tone::Danger);
        }
    }

    /// Run `setup` in the tab before its program.
    fn wrap_setup(
        &mut self,
        tab_id: &str,
        setup: &str,
        program: &str,
        args: &[String],
    ) -> crate::worktree_setup::WrappedLaunch {
        let dir = agent_link::link_dir(tab_id);
        let done = dir.join("setup-done");
        // Creates the private folder in which the end is marked.
        if let Err(err) = agent_link::write_private(&dir.join("setup"), setup) {
            tracing::warn!("cannot follow the setup command: {err}");
        } else {
            self.setup_tabs.insert(tab_id.to_string(), done.clone());
        }
        crate::worktree_setup::wrap_launch(setup, &self.cfg.shell(), &done, program, args)
    }

    pub fn create_tab(
        &mut self,
        mut launch: Launch,
        activate: bool,
        task_id: Option<String>,
    ) -> Result<(usize, Value), CommandError> {
        let tab_id = self.next_id("tab");
        let term_id = self.next_id("term");
        let task_token = task_id.as_deref().map(|tid| self.ensure_task_token(tid));
        let per_task_mcp = self.mcp_url_for(task_id.as_deref(), Some(&tab_id));
        let hook_url = self.hook_url_for(task_id.as_deref(), Some(&tab_id));
        let policy = launch
            .permission_policy
            .unwrap_or(self.cfg.default_permission_policy);
        let mut resumed = false;
        let mut agy_linked = false;
        if !launch.remote {
            // First, so that the settings of the agent win.
            let own = std::mem::take(&mut launch.env);
            launch.env = self.project_env_for(&launch.cwd);
            launch.env.extend(own);
        }

        let (pty_handle, acp_handle) = if launch.runtime == RuntimeKind::Acp {
            let acp_prog = launch.acp_command.clone().ok_or_else(|| {
                CommandError::new(format!("no acp_command configured for '{}'", launch.label))
            })?;
            let mut env = launch.env.clone();
            env.extend([
                ("KONSOL".to_string(), "1".to_string()),
                ("KONSOL_TAB_ID".to_string(), tab_id.clone()),
            ]);
            if let Some(url) = &per_task_mcp {
                env.push(("KONSOL_MCP_URL".to_string(), url.clone()));
            }
            if let Some(hurl) = &hook_url {
                env.push(("KONSOL_HOOK_URL".to_string(), hurl.clone()));
            }
            if let Some(tid) = &task_id {
                env.push(("KONSOL_TASK_ID".to_string(), tid.clone()));
            }
            if let Some(tok) = &task_token {
                env.push(("KONSOL_TASK_TOKEN".to_string(), tok.clone()));
            }
            if let Some(model) = &launch.model {
                env.push(("KONSOL_AGENT_MODEL".to_string(), model.clone()));
            }
            if launch.effort != EffortLevel::Default {
                env.push((
                    "KONSOL_AGENT_EFFORT".to_string(),
                    launch.effort.as_str().to_string(),
                ));
            }
            if let Some(role) = &launch.role_label {
                env.push(("KONSOL_AGENT_ROLE".to_string(), role.clone()));
            }
            if launch.family.as_deref() == Some("opencode")
                && let Some(oc_json) = build_opencode_config_content(
                    None,
                    launch.model.as_deref(),
                    launch.effort,
                    None,
                )
            {
                env.push(("OPENCODE_CONFIG_CONTENT".to_string(), oc_json));
            }
            let mut program = acp_prog.clone();
            let mut args = launch.acp_args.clone();
            if let Some(setup) = launch.setup.as_deref() {
                let run = self.wrap_setup(&tab_id, setup, &program, &args);
                (program, args) = (run.program, run.args);
                env.extend(run.env);
            }
            let mut mcp_servers = Vec::new();
            if let Some(url) = &per_task_mcp {
                let mut headers = vec![("X-Konsol-Tab-Id".to_string(), tab_id.clone())];
                if let Some(tid) = &task_id {
                    headers.push(("X-Konsol-Task-Id".to_string(), tid.clone()));
                }
                if let Some(tok) = &task_token {
                    headers.push(("X-Konsol-Token".to_string(), tok.clone()));
                }
                mcp_servers.push(AcpMcpServer::Http {
                    name: "konsol".to_string(),
                    url: url.clone(),
                    headers,
                });
            }
            let acp = AcpHandle::spawn(
                AcpSpawnRequest {
                    tag: term_id.clone(),
                    program,
                    args,
                    cwd: launch.cwd.clone(),
                    env,
                    mcp_servers,
                    resume_session_id: launch.resume_session_id.clone(),
                    client_version: env!("CARGO_PKG_VERSION").to_string(),
                    permission_policy: self.effective_permission_policy(policy),
                    scope: None,
                    model: launch
                        .model
                        .clone()
                        .filter(|m| !m.trim().is_empty() && m != "default"),
                    effort: launch.effort,
                },
                self.acp_tx.clone(),
            )
            .map_err(|err| {
                CommandError::new(format!("failed to start ACP agent '{acp_prog}': {err:#}"))
            })?;
            (None, Some(acp))
        } else {
            let mut args = launch.args.clone();
            let kind = AgentKind::from_name(launch.family.as_deref());
            let auto = self.cfg.auto_mode && policy != PermissionPolicy::ReadOnly;
            let link_dir = agent_link::link_dir(&tab_id);
            // Agents want an empty answer; `reply=none` asks for one.
            let link_url = hook_url.as_ref().map(|url| format!("{url}&reply=none"));
            if let Some(kind) = kind
                && auto
            {
                let help = agent_link::cli_help(&launch.program);
                let extra = agent_link::auto_mode_args(kind, &args, &help);
                args.extend(extra.iter().map(|a| a.to_string()));
            }
            append_model_effort_args(
                &mut args,
                launch.family.as_deref(),
                launch.model.as_deref(),
                launch.effort,
            );
            let mut extra_env: Vec<(String, String)> = launch.env.clone();
            if let Some(model) = &launch.model {
                extra_env.push(("KONSOL_AGENT_MODEL".to_string(), model.clone()));
            }
            if launch.effort != EffortLevel::Default {
                extra_env.push((
                    "KONSOL_AGENT_EFFORT".to_string(),
                    launch.effort.as_str().to_string(),
                ));
            }
            if let Some(role) = &launch.role_label {
                extra_env.push(("KONSOL_AGENT_ROLE".to_string(), role.clone()));
            }
            if (launch.family.as_deref() == Some("opencode")
                || launch.mcp_inject == McpInjectMode::OpenCodeEnv)
                && let Some(oc_json) = build_opencode_config_content(
                    per_task_mcp.as_deref(),
                    launch.model.as_deref(),
                    launch.effort,
                    // Only v2 knows `plugins`; v1 rejects unknown keys.
                    link_url
                        .as_deref()
                        .filter(|_| opencode_supports_standalone(&launch.program))
                        .and_then(|url| logged(agent_link::opencode_plugin(&link_dir, url))),
                )
            {
                extra_env.push(("OPENCODE_CONFIG_CONTENT".to_string(), oc_json));
                // OpenCode v2 attaches to a shared background service by default, which
                // ignores per-process OPENCODE_CONFIG_CONTENT (model + per-task MCP URL).
                // Pass `--standalone` when supported so this tab honors its own config.
                if !args.iter().any(|a| a == "--standalone" || a == "--server")
                    && opencode_supports_standalone(&launch.program)
                {
                    args.push("--standalone".to_string());
                }
            }
            if let Some(url) = &per_task_mcp {
                match launch.mcp_inject {
                    McpInjectMode::ClaudeConfig => {
                        if let Ok(path) = agent_link::write_claude_mcp(&link_dir, url) {
                            args.push("--mcp-config".to_string());
                            args.push(path.to_string_lossy().into_owned());
                        }
                    }
                    McpInjectMode::CodexFlag => {
                        args.push("-c".to_string());
                        args.push(format!("mcp_servers.konsol.url=\"{url}\""));
                        args.push("-c".to_string());
                        args.push(format!(
                            "mcp_servers.konsol.tool_timeout_sec={}",
                            agent_link::MCP_CALL_TIMEOUT_SECS
                        ));
                    }
                    McpInjectMode::OpenCodeEnv => {
                        // Already injected above via `build_opencode_config_content` (includes model/effort + mcp).
                    }
                    McpInjectMode::AntigravityConfig => {
                        let help = agent_link::cli_help(&launch.program);
                        if help.contains("--add-dir")
                            && help.contains("--no-server")
                            && let Some(hook) = &link_url
                        {
                            agy_linked = logged(agent_link::add_antigravity_dir(
                                &link_dir, url, hook, &mut args,
                            ))
                            .is_some();
                        }
                        if !agy_linked && let Some(agy_mcp) = self.antigravity_mcp_config_path() {
                            // Write the per-task/per-tab URL (with task+token) so
                            // Antigravity agents keep verified caller identity.
                            let _ = crate::models::upsert_antigravity_mcp_config(
                                &agy_mcp,
                                url.as_str(),
                            );
                        }
                    }
                    McpInjectMode::EnvOnly | McpInjectMode::None => {}
                }
            }
            if let Some(url) = &link_url {
                match kind {
                    Some(AgentKind::Claude) => {
                        logged(agent_link::add_claude_settings(
                            &link_dir, url, auto, &mut args,
                        ));
                    }
                    Some(AgentKind::Codex) => {
                        logged(agent_link::add_codex_notify(&link_dir, url, &mut args));
                    }
                    _ => {}
                }
            }
            if let (Some(kind), Some(id)) = (kind, launch.resume_session_id.as_deref()) {
                resumed = agent_link::add_resume_args(kind, id, &mut args);
            }
            if let Some(url) = &per_task_mcp
                && launch.label == "shell"
                && !launch.remote
                && self.cfg.features.shell_tools
            {
                let shell = self.cfg.shell();
                extra_env.extend(
                    logged(crate::shell_link::prepare(
                        &link_dir,
                        url,
                        auto,
                        &shell,
                        &launch.program,
                        &mut args,
                    ))
                    .unwrap_or_default(),
                );
            }
            let interactive_shell = konsol_term::is_interactive_shell(&launch.program, &args);
            let mut program = launch.program.clone();
            if let Some(setup) = launch.setup.as_deref() {
                let run = self.wrap_setup(&tab_id, setup, &program, &args);
                (program, args) = (run.program, run.args);
                extra_env.extend(run.env);
            }
            let mut req = SpawnRequest::new(&term_id, &program, launch.cwd.clone())
                .size(self.last_center_size.0, self.last_center_size.1)
                .args(args.iter().cloned());
            req.scrollback = self.cfg.scrollback_lines;
            req.env.push(("KONSOL_TAB_ID".to_string(), tab_id.clone()));
            // Task shells run agent-written input; keep it out of the user's
            // shell history. The user's own shell tabs keep their history.
            if (task_id.is_some() || cfg!(test)) && interactive_shell {
                req.env.extend(
                    konsol_term::NO_HISTORY_ENV.map(|(k, v)| (k.to_string(), v.to_string())),
                );
            }
            if let Some(url) = &per_task_mcp {
                req.env.push(("KONSOL_MCP_URL".to_string(), url.clone()));
            }
            if let Some(hurl) = &hook_url {
                req.env.push(("KONSOL_HOOK_URL".to_string(), hurl.clone()));
            }
            if let Some(tid) = &task_id {
                req.env.push(("KONSOL_TASK_ID".to_string(), tid.clone()));
            }
            if let Some(tok) = &task_token {
                req.env.push(("KONSOL_TASK_TOKEN".to_string(), tok.clone()));
            }
            req.env.extend(extra_env);
            let meta = crate::kept::KeptMeta {
                tab: tab_id.clone(),
                task: task_id.clone(),
                token: task_token.clone(),
                agent: launch.agent.clone(),
                label: launch.label.clone(),
                title: launch.title.clone(),
                cwd: launch.cwd.to_string_lossy().into_owned(),
                remote: launch.remote,
                antigravity: launch.mcp_inject == McpInjectMode::AntigravityConfig && !agy_linked,
                mcp_url: self.mcp_url.clone(),
            };
            let handle = self.spawn_terminal(req, &meta).map_err(|err| {
                CommandError::new(format!("failed to start '{}': {err:#}", launch.program))
            })?;
            (Some(handle), None)
        };
        let (left, right) = self.default_panels();
        // User-opened tabs get a unique title ("shell", "shell 2", ...);
        // orchestration task tabs keep their task title.
        let mut title = launch.title.clone();
        if task_id.is_none() {
            let base = title.clone();
            let mut n = 1;
            while self.tabs.iter().any(|t| t.title == title) {
                n += 1;
                title = format!("{base} {n}");
            }
        }
        let runtime_label = if acp_handle.is_some() { "acp" } else { "pty" };
        let tab = Tab {
            id: tab_id.clone(),
            title: title.clone(),
            custom_title: launch.remote,
            remote: launch.remote,
            agent_title_active: false,
            workspace: launch.cwd.clone(),
            workspace_display: display_path(&launch.cwd),
            terminal: TerminalSlot {
                id: term_id.clone(),
                program_label: launch.label.clone(),
                agent: launch.agent.clone(),
                handle: pty_handle,
                acp: acp_handle,
                transcript: Default::default(),
                acp_input: String::new(),
                acp_input_cursor: 0,
                acp_files: Vec::new(),
                wheel: Default::default(),
                acp_session_id: launch.resume_session_id.clone(),
                task_id: task_id.clone(),
            },
            left,
            right,
            scrollback: 0,
            cwd_from_osc7: false,
            project: None,
            run: None,
        };
        let idx = self.tabs.len();
        let was_empty = self.tabs.is_empty();
        let is_antigravity_pty = launch.mcp_inject == McpInjectMode::AntigravityConfig
            && launch.runtime == RuntimeKind::Pty
            && !agy_linked;
        self.tabs.push(tab);
        self.state_dirty = true;
        if resumed {
            self.resumed_tabs.insert(tab_id.clone(), Instant::now());
        }
        if is_antigravity_pty {
            self.antigravity_tabs.insert(tab_id.clone());
            self.sync_antigravity_mcp_config();
        }
        if activate || was_empty {
            self.active = idx;
            self.panel_selected = [None, None];
            if activate {
                self.active_orchestration = None;
                self.active_project = None;
                self.editor.front = false;
            }
        }
        self.log_activity(
            "tab",
            format!("Opened tab '{}' ({})", title, launch.label),
            Tone::Info,
            Some(tab_id.clone()),
            task_id.clone(),
        );
        if task_id.is_none() {
            self.spawn_auto_trust_watcher(idx);
        }
        let value = json!({
            "tab_id": tab_id,
            "terminal_id": term_id,
            "title": title,
            "program": launch.label,
            "runtime": runtime_label,
            "workspace": launch.cwd.to_string_lossy(),
            "cwd": launch.cwd.to_string_lossy(),
            "active": self.tabs.get(self.active).is_some_and(|t| t.id == tab_id),
            "index": idx + 1,
        });
        Ok((idx, value))
    }

    pub fn select_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.active_orchestration = None;
        self.active_project = None;
        self.editor.front = false;
        self.toolbar_general = false;
        self.toolbar_scope_project = None;
        if idx == self.active {
            return;
        }
        self.active = idx;
        self.panel_selected = [None, None];
    }

    fn select_relative(&mut self, delta: i32) {
        if self.tabs.is_empty() {
            return;
        }
        let len = self.tabs.len() as i32;
        let next = (self.active as i32 + delta).rem_euclid(len) as usize;
        self.select_tab(next);
    }

    pub fn open_rename_tab(&mut self, tab_id: &str) {
        if let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) {
            let value = tab.title.clone();
            let cursor = value.chars().count();
            self.overlay = Some(Overlay::Rename {
                target: RenameTarget::Tab(tab.id.clone()),
                value,
                cursor,
            });
        }
    }

    pub(crate) fn rename_tab(&mut self, idx: usize, title: &str) -> Result<Value, CommandError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(CommandError::new("tab title must not be empty"));
        }
        if title.chars().count() > 80 {
            return Err(CommandError::new(
                "tab title is too long (max 80 characters)",
            ));
        }
        let tab = self
            .tabs
            .get_mut(idx)
            .ok_or_else(|| CommandError::new("tab not found"))?;
        tab.title = title.to_string();
        tab.custom_title = true;
        let id = tab.id.clone();
        Ok(json!({ "tab_id": id, "title": title }))
    }

    pub(crate) fn close_tab(&mut self, idx: usize) -> Result<Value, CommandError> {
        if idx >= self.tabs.len() {
            return Err(CommandError::new("tab not found"));
        }
        let (tab_id, tab_title, handle, acp) = {
            let tab = &self.tabs[idx];
            (
                tab.id.clone(),
                tab.title.clone(),
                tab.terminal.handle.clone(),
                tab.terminal.acp.clone(),
            )
        };
        let mut attached: Vec<usize> = Vec::new();
        for (i, task) in self.tasks.iter_mut().enumerate() {
            if task.tab_id.as_deref() == Some(tab_id.as_str()) {
                if !task.status.is_terminal() {
                    task.status = TaskStatus::Cancelled;
                    if task.note.is_none() {
                        task.note = Some("tab closed".to_string());
                    }
                    task.updated_at = clock_now();
                }
                task.tab_id = None;
                task.terminal_id = None;
                attached.push(i);
            }
        }
        for orch in &mut self.orchestrations {
            for member in &mut orch.agents {
                if member.tab_id.as_deref() == Some(tab_id.as_str()) {
                    member.tab_id = None;
                }
            }
        }
        if let Some(handle) = &handle {
            handle.kill();
        }
        if let Some(acp) = &acp {
            acp.kill();
        }
        if let Some(run) = &self.tabs[idx].run {
            run.clean_up();
        }
        self.tabs.remove(idx);
        self.state_dirty = true;
        let kept = handle.as_ref().and_then(|h| h.kept_name());
        agent_link::remove_link_dir(&tab_id, kept);
        drop(handle);
        drop(acp);
        self.hook_tabs.remove(&tab_id);
        self.attention.remove(&tab_id);
        self.busy_tabs.remove(&tab_id);
        self.setup_tabs.remove(&tab_id);
        self.resumed_tabs.remove(&tab_id);
        if self.antigravity_tabs.remove(&tab_id) {
            self.sync_antigravity_mcp_config();
        }
        // Closing a task's tab by hand cancels it; let its parent know.
        for i in attached {
            if self.tasks[i].status == TaskStatus::Cancelled {
                self.stop_verification(i);
            }
            self.notify_parent_if_needed(i);
        }
        if self.tabs.is_empty() {
            self.active = 0;
            self.panel_selected = [None, None];
            self.log_activity(
                "tab",
                format!("Closed tab '{tab_title}'"),
                Tone::Muted,
                None,
                None,
            );
            let spec = TabSpec {
                title: None,
                command: None,
                agent: None,
                cwd: None,
            };
            let launch = self.resolve_launch(&spec)?;
            self.create_tab(launch, true, None)?;
            self.focus = Focus::Center;
        } else {
            if idx < self.active {
                self.active -= 1;
            } else if idx == self.active {
                self.active = idx.min(self.tabs.len() - 1);
                self.panel_selected = [None, None];
            }
            self.log_activity(
                "tab",
                format!("Closed tab '{tab_title}'"),
                Tone::Muted,
                None,
                None,
            );
        }
        Ok(json!({
            "closed_tab": tab_id,
            "title": tab_title,
            "active_tab": self.tabs.get(self.active).map(|t| t.id.clone()),
        }))
    }

    fn open_agent_picker(&mut self) {
        let len = self.agent_names_ordered().len();
        if len == 0 {
            self.toast("No agent presets configured", Tone::Warning);
            return;
        }
        self.overlay = Some(Overlay::AgentPicker { selected: 0, len });
    }

    fn spawn_from_picker(&mut self, index: usize) {
        let Some(name) = self.agent_names_ordered().into_iter().nth(index) else {
            return;
        };
        self.spawn_agent_tab(&name);
    }

    pub(crate) fn spawn_agent_tab(&mut self, name: &str) {
        let name = name.to_string();
        let spec = TabSpec {
            title: Some(name.clone()),
            command: None,
            agent: Some(name.clone()),
            cwd: None,
        };
        match self.resolve_launch(&spec) {
            Ok(launch) => match self.create_tab(launch, true, None) {
                Ok(_) => {
                    self.focus = Focus::Center;
                    self.panel_selected = [None, None];
                }
                Err(err) => self.toast(err.to_string(), Tone::Danger),
            },
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }

    fn new_shell_tab(&mut self) {
        let spec = TabSpec {
            title: None,
            command: None,
            agent: Some("shell".to_string()),
            cwd: None,
        };
        match self.resolve_launch(&spec) {
            Ok(launch) => match self.create_tab(launch, true, None) {
                Ok(_) => {
                    self.focus = Focus::Center;
                    self.panel_selected = [None, None];
                }
                Err(err) => self.toast(err.to_string(), Tone::Danger),
            },
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }

    fn resize_panel(&mut self, side: Side, delta: i16) {
        let width = match side {
            Side::Left => &mut self.left_width,
            Side::Right => &mut self.right_width,
        };
        let next = (*width as i16 + delta).clamp(16, 46) as u16;
        *width = next;
        match side {
            Side::Left => self.cfg.ui.left_width = next,
            Side::Right => self.cfg.ui.right_width = next,
        }
        self.persist_ui_widths();
    }

    /// Persist resized sidebar widths into config.toml.
    pub fn persist_ui_widths(&mut self) {
        #[cfg(not(test))]
        if let Ok(path) = crate::config::Config::path()
            && let Err(err) = self.cfg.save_to(&path)
        {
            tracing::warn!("failed to save UI widths to {}: {err:#}", path.display());
        }
    }

    /// Toggle Action Ribbon edit mode from the far-right ✎ icon.
    pub fn toggle_toolbar_edit_mode(&mut self) {
        self.toolbar_edit_mode = !self.toolbar_edit_mode;
        self.toolbar_drag = None;
        self.needs_draw = true;
        if self.toolbar_edit_mode {
            self.toast(
                "Action bar edit mode: drag to reorder · × delete · click to edit · Esc exit",
                Tone::Info,
            );
        } else {
            self.toast("Action bar edit mode off", Tone::Muted);
        }
    }

    /// While dragging in edit mode, reorder the dragged button within its
    /// scope using midpoint targets. Reordering only mutates memory; the
    /// updated order is persisted once on mouse-up.
    fn drag_toolbar_to(&mut self, column: u16) {
        let Some(drag) = self.toolbar_drag.clone() else {
            return;
        };
        let prefix = format!("@tb:{}:", drag.scope.as_str());
        let mut rects: Vec<(u16, u16, String)> = self
            .hits
            .toolbar_hits
            .iter()
            .filter_map(|(rect, tok)| {
                tok.strip_prefix(&prefix)
                    .map(|id| (rect.x, rect.x.saturating_add(rect.width), id.to_string()))
            })
            .collect();
        rects.sort_by_key(|(x0, _, _)| *x0);
        if rects.is_empty() {
            return;
        }
        let ids = self.toolbar_scope_ids(drag.scope);
        let Some(from) = ids.iter().position(|id| id == &drag.id) else {
            return;
        };
        // Desired insertion index = number of other buttons whose midpoint is
        // left of the cursor. Using midpoints prevents jitter/ping-pong when
        // dragging buttons of different widths.
        let mut to = 0usize;
        for (x0, x1, id) in &rects {
            if id == &drag.id {
                continue;
            }
            let mid = x0.saturating_add(*x1) / 2;
            if column > mid {
                to += 1;
            }
        }
        let max_idx = ids.len().saturating_sub(1);
        let to = to.min(max_idx);
        if from != to && self.reorder_toolbar_button_live(drag.scope, &drag.id, to) {
            if let Some(d) = self.toolbar_drag.as_mut() {
                d.moved = true;
                d.changed = true;
            }
            self.needs_draw = true;
        }
    }

    /// Collapse/expand the left menu from the top-bar toggle or a click.
    pub fn toggle_left_sidebar(&mut self) {
        if self.zoom {
            self.zoom = false;
            self.left_collapsed = false;
            self.needs_draw = true;
            return;
        }
        self.left_collapsed = !self.left_collapsed;
        if self.left_collapsed && self.focus == Focus::Left {
            self.focus = Focus::Center;
        }
        self.clear_selection();
        self.resizing_left = None;
        self.needs_draw = true;
    }

    // ------------------------------------------------------------------
    // Terminal I/O
    // ------------------------------------------------------------------

    pub fn write_terminal(
        &mut self,
        tab_idx: usize,
        text: &str,
        submit: bool,
    ) -> Result<(), CommandError> {
        let tab = self
            .tabs
            .get(tab_idx)
            .ok_or_else(|| CommandError::new("tab not found"))?;
        let title = tab.title.clone();
        // Claude Code reports the start of a turn itself and waits for us.
        let reports = tab.terminal.acp.is_none()
            && tab.terminal.agent.as_deref().is_some_and(|a| {
                AgentKind::from_name(Some(self.agent_family(a))) == Some(AgentKind::Claude)
            });
        if submit && !reports {
            self.checkpoint_before_turn(tab_idx, text);
        }
        let tab = &mut self.tabs[tab_idx];
        if let Some(acp) = tab.terminal.acp.clone() {
            if !acp.is_alive() {
                return Err(CommandError::new(format!(
                    "ACP agent of tab '{title}' has exited"
                )));
            }
            tab.scrollback = 0;
            if submit {
                tab.terminal.transcript.push(TranscriptEntry {
                    at: clock_now(),
                    kind: TranscriptKind::Prompt,
                    title: None,
                    text: text.to_string(),
                    tone: Tone::Accent,
                    status: None,
                    call_id: None,
                });
                let files = Self::take_attached(&mut tab.terminal.acp_files, text);
                acp.send_prompt_with(text.to_string(), files);
            } else {
                text_input::insert_str(
                    &mut tab.terminal.acp_input,
                    &mut tab.terminal.acp_input_cursor,
                    text,
                    1_000_000,
                );
            }
            return Ok(());
        }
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
        let written = if submit {
            handle.submit_text(text)
        } else {
            handle.write_text(text, false)
        };
        written
            .map_err(|e| CommandError::new(format!("failed to write to terminal '{title}': {e}")))
    }

    pub fn terminal_read_value(
        &self,
        tab_idx: usize,
        include_scrollback: bool,
        max_lines: usize,
    ) -> Result<Value, CommandError> {
        let tab = self
            .tabs
            .get(tab_idx)
            .ok_or_else(|| CommandError::new("tab not found"))?;
        if let Some(acp) = &tab.terminal.acp {
            let text = tab.terminal.transcript_text(max_lines);
            return Ok(json!({
                "tab_id": tab.id,
                "terminal_id": tab.terminal.id,
                "title": tab.title,
                "workspace": tab.workspace.to_string_lossy(),
                "program": tab.terminal.program_label,
                "agent": tab.terminal.agent,
                "runtime": "acp",
                "acp_session_id": tab.terminal.acp_session_id,
                "alive": acp.is_alive(),
                "busy": acp.is_busy(),
                "exit_code": acp.exit_code(),
                "bytes_read": text.len() as u64,
                "idle_ms": if acp.is_busy() { 0 } else { 5000 },
                "text": text,
            }));
        }
        let handle = tab
            .terminal
            .handle
            .as_ref()
            .ok_or_else(|| CommandError::new(format!("tab '{}' has no terminal", tab.title)))?;
        let rt = handle.runtime();
        let text = handle.screen_text(include_scrollback, max_lines);
        Ok(json!({
            "tab_id": tab.id,
            "terminal_id": tab.terminal.id,
            "title": tab.title,
            "workspace": tab.workspace.to_string_lossy(),
            "program": tab.terminal.program_label,
            "agent": tab.terminal.agent,
            "runtime": "pty",
            "alive": rt.alive,
            "exit_code": rt.exit_code,
            "bytes_read": rt.bytes_read,
            "idle_ms": rt.idle_ms(),
            "text": text,
        }))
    }

    pub(crate) fn mark_task_active_for_tab(&mut self, tab_idx: usize) {
        let Some(tab_id) = self.tabs.get(tab_idx).map(|t| t.id.clone()) else {
            return;
        };
        for task in self.tasks.iter_mut() {
            if task.tab_id.as_deref() == Some(tab_id.as_str())
                && matches!(task.status, TaskStatus::Waiting | TaskStatus::Starting)
            {
                task.status = TaskStatus::Working;
                task.parent_needs_input_notified = false;
                task.updated_at = clock_now();
            }
        }
    }

    // ------------------------------------------------------------------
    // Actions
    // ------------------------------------------------------------------

    pub fn find_action(&self, action_id: &str) -> Option<(usize, ActionSpec)> {
        for (ti, tab) in self.tabs.iter().enumerate() {
            for panel in [&tab.left, &tab.right] {
                for widget in &panel.widgets {
                    if let WidgetBody::Actions { buttons } = &widget.body {
                        for button in buttons {
                            if button.id.as_deref() == Some(action_id) {
                                return Some((ti, button.action.clone()));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub fn prepare_action(
        &mut self,
        origin: usize,
        action: ActionSpec,
    ) -> Result<PreparedAction, CommandError> {
        match action {
            ActionSpec::TerminalInput { text, submit } => {
                self.write_terminal(origin, &text, submit)?;
                self.mark_task_active_for_tab(origin);
                let tab_id = self.tabs.get(origin).map(|t| t.id.clone());
                Ok(PreparedAction::Done(json!({
                    "ok": true,
                    "kind": "terminal_input",
                    "tab_id": tab_id,
                    "submitted": submit,
                })))
            }
            ActionSpec::Notify { message, level } => {
                let tone = level.unwrap_or(Tone::Info);
                self.toast(message.clone(), tone);
                self.log_activity("notify", message.clone(), tone, None, None);
                Ok(PreparedAction::Done(json!({
                    "ok": true,
                    "kind": "notify",
                    "message": message,
                })))
            }
            ActionSpec::SelectTab { tab } => {
                let idx = self.resolve_tab(Some(&tab))?;
                self.select_tab(idx);
                self.focus = Focus::Center;
                Ok(PreparedAction::Done(json!({
                    "ok": true,
                    "kind": "select_tab",
                    "active_tab": self.tabs[idx].id,
                })))
            }
            ActionSpec::OpenTab {
                title,
                agent,
                command,
                cwd,
            } => Ok(PreparedAction::Deferred(AppCommand::TabCreate {
                spec: TabSpec {
                    title,
                    command,
                    agent,
                    cwd,
                },
                activate: true,
            })),
            ActionSpec::RunCommand {
                title,
                command,
                cwd,
                worktree,
                activate,
            } => Ok(PreparedAction::Deferred(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title,
                    prompt: None,
                    agent: None,
                    command: Some(command),
                    cwd,
                    worktree,
                    base: None,
                    activate: Some(activate),
                    parent: None,
                    ..Default::default()
                },
                activate,
            })),
            ActionSpec::AgentTask {
                title,
                prompt,
                agent,
                cwd,
                worktree,
                base,
                activate,
            } => Ok(PreparedAction::Deferred(AppCommand::TaskCreate {
                spec: TaskSpec {
                    title,
                    prompt: Some(prompt),
                    agent,
                    command: None,
                    cwd,
                    worktree,
                    base,
                    activate: Some(activate),
                    parent: None,
                    ..Default::default()
                },
                activate,
            })),
            ActionSpec::PermissionRespond {
                request_id,
                decision,
            } => Ok(PreparedAction::Deferred(AppCommand::PermissionRespond {
                request_id,
                decision,
            })),
            ActionSpec::OpenDialog { dialog_id } => {
                let origin_tab = self.tabs.get(origin).map(|t| t.id.clone());
                self.open_custom_dialog(&dialog_id, origin_tab);
                Ok(PreparedAction::Done(json!({
                    "ok": true,
                    "kind": "open_dialog",
                    "dialog_id": dialog_id,
                })))
            }
        }
    }

    /// Handle the pseudo actions of the left navigation (shells, tasks,
    /// "+ New shell", "+ New" orchestration). Returns true when `id` was a
    /// navigation id.
    fn activate_nav_pseudo(&mut self, id: &str) -> bool {
        if self.activate_file_row(id) {
            return true;
        }
        if let Some(orch_id) = id.strip_prefix("@orch:") {
            self.select_orchestration(orch_id);
            return true;
        }
        if let Some(rest) = id.strip_prefix("@orch-agent:") {
            if let Some((orch_id, agent_id)) = rest.split_once(':') {
                self.select_orchestration(orch_id);
                if let Some(orch) = self.orchestrations.iter().find(|o| o.id == orch_id)
                    && let Some(pos) = orch.agents.iter().position(|a| a.id == agent_id)
                {
                    self.orch_selected_agent.insert(orch_id.to_string(), pos);
                }
            }
            return true;
        }
        if let Some(tab_id) = id.strip_prefix("@tab:") {
            match self.tabs.iter().position(|t| t.id == tab_id) {
                Some(idx) => {
                    self.active_orchestration = None;
                    self.select_tab(idx);
                    self.focus = Focus::Center;
                }
                None => self.toast("That tab is no longer open", Tone::Warning),
            }
            return true;
        }
        if let Some(task_id) = id.strip_prefix("@task:") {
            match self.tasks.iter().find(|t| t.id == task_id) {
                Some(task) => match task.tab_id.as_deref() {
                    Some(tab_id) => match self.tabs.iter().position(|t| t.id == tab_id) {
                        Some(idx) => {
                            self.active_orchestration = None;
                            self.select_tab(idx);
                            self.focus = Focus::Center;
                        }
                        None => self.toast("That task's tab is no longer open", Tone::Warning),
                    },
                    None => self.toast(
                        format!("Task '{}' has no open tab", task.title),
                        Tone::Warning,
                    ),
                },
                None => self.toast("That task no longer exists", Tone::Warning),
            }
            return true;
        }
        if let Some(project_id) = id.strip_prefix("@project:") {
            self.select_project(project_id);
            return true;
        }
        if let Some(remote_id) = id.strip_prefix("@remote:") {
            self.open_remote_shell(remote_id);
            return true;
        }
        if let Some(project_id) = id.strip_prefix("@project-shell:") {
            self.open_project_shell(project_id);
            return true;
        }
        match id {
            "@nav:toggle" => {
                self.toggle_left_sidebar();
                true
            }
            "@new-remote-ssh" => {
                self.open_remote_editor(RemoteKind::Ssh, None);
                true
            }
            "@new-remote-sftp" => {
                self.open_remote_editor(RemoteKind::Sftp, None);
                true
            }
            "@new-shell" => {
                self.new_shell_tab();
                true
            }
            "@new-orchestration" => {
                self.open_new_orchestration_dialog();
                true
            }
            "@new-project" => {
                self.open_folder_picker(None);
                true
            }
            "@list-projects" => {
                self.open_projects_list();
                true
            }
            _ => false,
        }
    }

    /// Synchronous path used by keyboard/mouse interaction.
    pub fn activate_ui_action(&mut self, id: &str) {
        if self.activate_nav_pseudo(id) {
            return;
        }
        match self.find_action(id) {
            None => self.toast(format!("Action '{id}' not found"), Tone::Warning),
            Some((origin, action)) => match self.prepare_action(origin, action) {
                Ok(PreparedAction::Done(_)) => {}
                Ok(PreparedAction::Deferred(cmd)) => self.pending_commands.push(cmd),
                Err(err) => self.toast(err.to_string(), Tone::Danger),
            },
        }
    }

    /// Async path used by the MCP `action_invoke` tool: deferred actions are
    /// awaited before returning.
    #[allow(dead_code)]
    pub async fn invoke_action_async(&mut self, id: &str) -> Result<Value, CommandError> {
        self.invoke_action_async_as(
            CallerIdentity {
                operator: true,
                ..Default::default()
            },
            id,
        )
        .await
    }

    /// Invoke an action while preserving the originating caller's identity so
    /// deferred commands (TaskCreate/TabCreate) stay bound by the caller's
    /// permission ceiling instead of silently escalating to operator rights.
    pub async fn invoke_action_async_as(
        &mut self,
        caller: CallerIdentity,
        id: &str,
    ) -> Result<Value, CommandError> {
        if let Some(tab_id) = id.strip_prefix("@tab:") {
            let idx = self
                .tabs
                .iter()
                .position(|t| t.id == tab_id)
                .ok_or_else(|| CommandError::new(format!("tab '{tab_id}' is not open")))?;
            self.select_tab(idx);
            self.focus = Focus::Center;
            return Ok(json!({
                "ok": true,
                "kind": "select_tab",
                "active_tab": tab_id,
            }));
        }
        if let Some(task_id) = id.strip_prefix("@task:") {
            let task = self
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .cloned()
                .ok_or_else(|| CommandError::new(format!("task '{task_id}' not found")))?;
            let tab_id = task.tab_id.ok_or_else(|| {
                CommandError::new(format!("task '{}' has no open tab", task.title))
            })?;
            let idx = self
                .tabs
                .iter()
                .position(|t| t.id == tab_id)
                .ok_or_else(|| CommandError::new(format!("tab '{tab_id}' is not open")))?;
            self.select_tab(idx);
            self.focus = Focus::Center;
            return Ok(
                json!({ "ok": true, "kind": "select_task", "task_id": task_id, "active_tab": tab_id }),
            );
        }
        match id {
            "@new-shell" => {
                let spec = TabSpec {
                    title: None,
                    command: None,
                    agent: Some("shell".to_string()),
                    cwd: None,
                };
                return self
                    .execute_command_as(
                        caller.clone(),
                        AppCommand::TabCreate {
                            spec,
                            activate: true,
                        },
                    )
                    .await;
            }
            "@new-orchestration" => {
                return Err(CommandError::new(
                    "the + New orchestration dialog is interactive; use task_create / delegate_task instead",
                ));
            }
            _ => {}
        }
        let (origin, action) = self
            .find_action(id)
            .ok_or_else(|| CommandError::new(format!("action '{id}' not found")))?;
        match self.prepare_action(origin, action)? {
            PreparedAction::Done(value) => Ok(value),
            PreparedAction::Deferred(cmd) => self.execute_command_as(caller, cmd).await,
        }
    }

    // ------------------------------------------------------------------
    // Internal signals, terminal events, ticks
    // ------------------------------------------------------------------

    pub fn handle_signal(&mut self, signal: AppSignal) {
        match signal {
            AppSignal::SendPrompt {
                tab_id,
                terminal_id,
                text,
            } => {
                let Some(idx) = self
                    .tabs
                    .iter()
                    .position(|t| t.id == tab_id && t.terminal.id == terminal_id)
                else {
                    return;
                };
                if let Err(err) = self.write_terminal(idx, &text, true) {
                    self.toast(err.to_string(), Tone::Danger);
                    return;
                }
                for task in self.tasks.iter_mut() {
                    if task.terminal_id.as_deref() == Some(terminal_id.as_str())
                        && matches!(task.status, TaskStatus::Starting | TaskStatus::Waiting)
                    {
                        task.status = TaskStatus::Working;
                        task.parent_needs_input_notified = false;
                        if task
                            .note
                            .as_deref()
                            .is_some_and(|n| n.starts_with("awaiting "))
                        {
                            task.note = None;
                        }
                        task.updated_at = clock_now();
                    }
                }
            }
            AppSignal::PromptBlocked {
                tab_id,
                task_id,
                reason,
            } => {
                let mut task_title = task_id.clone();
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    task_title = task.title.clone();
                    if !task.status.is_terminal() {
                        task.status = TaskStatus::Waiting;
                        task.note = Some(format!("awaiting {reason} — open tab & confirm"));
                        task.updated_at = clock_now();
                    }
                }
                self.toast(
                    format!("{task_title}: {reason} — switch to tab & confirm"),
                    Tone::Warning,
                );
                self.log_activity(
                    "trust",
                    format!("Paused prompt for '{task_title}': waiting for {reason}"),
                    Tone::Warning,
                    Some(tab_id),
                    Some(task_id.clone()),
                );
                if let Some(idx) = self.tasks.iter().position(|t| t.id == task_id) {
                    self.notify_parent_needs_input(idx, &format!("waiting for {reason}"));
                }
            }
            AppSignal::PromptTimedOut {
                tab_id,
                task_id,
                reason,
            } => {
                let mut task_title = task_id.clone();
                if let Some(task) = self.tasks.iter_mut().find(|t| t.id == task_id) {
                    task_title = task.title.clone();
                    if !task.status.is_terminal() {
                        task.status = TaskStatus::Waiting;
                        task.note = Some(format!(
                            "prompt timed out waiting for {reason} — type prompt manually in tab"
                        ));
                        task.updated_at = clock_now();
                    }
                }
                self.toast(
                    format!("{task_title}: prompt timed out ({reason}) — open tab"),
                    Tone::Danger,
                );
                self.log_activity(
                    "trust",
                    format!("Prompt delivery timed out for '{task_title}' ({reason})"),
                    Tone::Danger,
                    Some(tab_id),
                    Some(task_id.clone()),
                );
                if let Some(idx) = self.tasks.iter().position(|t| t.id == task_id) {
                    self.notify_parent_needs_input(
                        idx,
                        &format!("prompt timed out waiting for {reason}"),
                    );
                }
            }
            AppSignal::TrustAutoConfirmed {
                tab_id,
                task_id,
                title,
            } => {
                if let Some(tid) = task_id.as_deref()
                    && let Some(task) = self.tasks.iter_mut().find(|t| t.id == tid)
                    && task
                        .note
                        .as_deref()
                        .is_some_and(|n| n.contains("folder trust"))
                {
                    task.note = None;
                    task.updated_at = clock_now();
                }
                self.log_activity(
                    "trust",
                    format!("Auto-confirmed folder trust for '{title}'"),
                    Tone::Info,
                    Some(tab_id),
                    task_id,
                );
            }
            AppSignal::UsageSnapshot(snapshot) => {
                self.usage_snapshot = *snapshot;
                self.usage_loading = false;
                self.usage_last_refresh = Some(Instant::now());
                if matches!(self.overlay, Some(Overlay::Usage)) {
                    self.needs_draw = true;
                }
            }
            AppSignal::SystemStats(stats) => {
                let before = crate::sysmon::format_stats_line(&self.sys_stats);
                let before_ports = self.sys_stats.listening_ports.clone();
                self.sys_stats = *stats;
                self.sys_stats_pending = false;
                self.sys_stats_at = Instant::now();
                let after = crate::sysmon::format_stats_line(&self.sys_stats);
                if before != after
                    || before_ports != self.sys_stats.listening_ports
                    || matches!(self.overlay, Some(Overlay::TaskManager { .. }))
                {
                    self.needs_draw = true;
                }
            }
            AppSignal::PluginInstallFinished { id, ok, message } => {
                self.refresh_plugins();
                if let Some(p) = self.plugins.iter_mut().find(|p| p.id == id) {
                    p.installing = false;
                    p.installed = p.check_installed();
                    let name = p.name.clone();
                    if ok && p.installed {
                        p.status_note = Some("ready".to_string());
                        self.toast(format!("Installed {name}"), Tone::Success);
                    } else if ok {
                        p.status_note = Some("installed (check PATH)".to_string());
                        self.toast(
                            format!("{name}: install finished (restart shell if PATH changed)"),
                            Tone::Info,
                        );
                    } else {
                        p.status_note = Some(clamp_text(&message, 40));
                        self.toast(
                            format!("{name} install failed: {}", clamp_text(&message, 48)),
                            Tone::Danger,
                        );
                    }
                }
            }
            AppSignal::ShellCwdUpdated { tab_id, cwd } => {
                if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
                    self.apply_tab_cwd(idx, cwd);
                }
            }
            AppSignal::ModelsDiscovered {
                agent,
                models,
                source,
            } => {
                self.discovering_models.remove(&agent);
                self.discovered_models
                    .insert(agent.clone(), (models, source.clone()));
                // If the Model picker is currently open for this agent, refresh it live!
                if let Some(Overlay::OrchModelPicker {
                    orch_id,
                    agent_id,
                    agent_name,
                    selected,
                    models: picker_models,
                    source: picker_source,
                    loading,
                    ..
                }) = self.overlay.as_mut()
                    && *agent_name == agent
                {
                    let cur = self
                        .orchestrations
                        .iter()
                        .find(|o| o.id == *orch_id)
                        .and_then(|o| o.agents.iter().find(|a| a.id == *agent_id))
                        .and_then(|a| a.model.clone());
                    let mut next = vec!["default".to_string()];
                    if let Some((live, _)) = self.discovered_models.get(&agent) {
                        for m in live {
                            if !next.contains(m) {
                                next.push(m.clone());
                            }
                        }
                    }
                    if let Some(c) = cur
                        && !c.trim().is_empty()
                        && !next.contains(&c)
                    {
                        next.push(c);
                    }
                    *picker_models = next;
                    *picker_source = source;
                    *loading = false;
                    if *selected > picker_models.len() {
                        *selected = 0;
                    }
                }
            }
            AppSignal::VerificationFinished {
                task_id,
                command,
                passed,
                exit_code,
                output,
                attempts,
                epoch,
                completion_gate,
            } => {
                self.handle_verification_finished(
                    &task_id,
                    command,
                    passed,
                    exit_code,
                    output,
                    attempts,
                    epoch,
                    completion_gate,
                );
            }
            AppSignal::Then(callback) => callback.run(self),
            AppSignal::MergeFinished { id, result } => {
                // Finalized in `drain_pending`, which may run async git cleanup.
                self.finished_merges.push((id, result));
            }
        }
    }

    // ------------------------------------------------------------------
    // Task turn lifecycle
    // ------------------------------------------------------------------

    /// Abort a running verification (if any) and invalidate its result.
    pub(crate) fn stop_verification(&mut self, idx: usize) {
        if let Some(job) = self.verify_jobs.remove(&self.tasks[idx].id) {
            job.abort.abort();
        }
        let task = &mut self.tasks[idx];
        if task.verifying {
            task.verifying = false;
            task.verify_epoch = task.verify_epoch.wrapping_add(1);
        }
    }

    /// Whether a completion gate (not a manual `task_verify`) is running.
    fn completion_gate_running(&self, idx: usize) -> bool {
        self.tasks[idx].verifying
            && self
                .verify_jobs
                .get(&self.tasks[idx].id)
                .is_none_or(|j| j.completion_gate)
    }

    /// Forget the previous turn's report: new work must be reported and
    /// verified again.
    pub(crate) fn reset_turn(&mut self, idx: usize) {
        self.stop_verification(idx);
        let task = &mut self.tasks[idx];
        task.verification = None;
        task.completion = None;
        task.parent_notified = false;
        task.parent_needs_input_notified = false;
        task.updated_at = clock_now();
    }

    /// New work was delivered to the task's agent.
    pub(crate) fn begin_turn(&mut self, idx: usize) {
        self.reset_turn(idx);
        self.tasks[idx].status = TaskStatus::Working;
        self.turn_running(idx);
    }

    /// The agent continues its current turn (permission answered, wake-up...).
    pub(crate) fn resume_turn(&mut self, idx: usize) {
        let task = &mut self.tasks[idx];
        task.status = TaskStatus::Working;
        task.parent_needs_input_notified = false;
        task.updated_at = clock_now();
        self.turn_running(idx);
    }

    /// True while typing into the tab could answer a permission request or an
    /// interactive menu instead of reaching the agent's prompt.
    pub(crate) fn tab_awaits_user_choice(&self, tab_idx: usize) -> bool {
        let tab = &self.tabs[tab_idx];
        self.permissions
            .iter()
            .any(|p| p.status.is_pending() && p.tab_id == tab.id)
            || tab.terminal.handle.as_ref().is_some_and(|h| {
                h.is_alive()
                    && crate::commands::screen_has_blocking_prompt(&h.screen_text(false, 30))
            })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle_verification_finished(
        &mut self,
        task_id: &str,
        command: String,
        passed: bool,
        exit_code: Option<i32>,
        output: String,
        attempts: u32,
        epoch: u64,
        completion_gate: bool,
    ) {
        let Some(idx) = self.tasks.iter().position(|t| t.id == task_id) else {
            return;
        };
        // Cancelled tasks are terminally locked and must never be resurrected
        // by a delayed verification result.
        if self.tasks[idx].status == TaskStatus::Cancelled {
            self.tasks[idx].verifying = false;
            return;
        }
        // Stale async result from an older verification run / interrupted turn.
        if !self.tasks[idx].verifying || self.tasks[idx].verify_epoch != epoch {
            return;
        }
        let capped_output = cap_verify_output(&output, 8192);
        let result = VerificationResult {
            command: command.clone(),
            passed,
            exit_code,
            output: capped_output.clone(),
            attempts,
            ran_at: clock_now(),
        };
        self.verify_jobs.remove(task_id);
        let (title, max_retries, tab_id) = {
            let task = &mut self.tasks[idx];
            task.verifying = false;
            task.verification = Some(result);
            task.updated_at = clock_now();
            (
                task.title.clone(),
                task.max_verify_retries,
                task.tab_id.clone(),
            )
        };
        if !completion_gate {
            let task = &mut self.tasks[idx];
            task.note = Some(if passed {
                format!("verified ({command})")
            } else {
                format!("verification failed: {command}")
            });
            if let Some(tid) = &tab_id
                && let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tid)
                && tab.terminal.is_acp()
            {
                tab.terminal.transcript.push(TranscriptEntry {
                    at: clock_now(),
                    kind: TranscriptKind::System,
                    title: Some(format!(
                        "Task verification {}: {command}",
                        if passed { "passed" } else { "failed" }
                    )),
                    text: clamp_text(&capped_output, 400),
                    tone: if passed { Tone::Success } else { Tone::Danger },
                    status: Some(if passed { "passed" } else { "failed" }.into()),
                    call_id: None,
                });
            }
            self.log_activity(
                "verify",
                format!(
                    "Verification {} for '{title}' ({command})",
                    if passed { "passed" } else { "failed" }
                ),
                if passed { Tone::Success } else { Tone::Danger },
                tab_id,
                Some(task_id.to_string()),
            );
            self.persist_state(
                Some("task_verify"),
                Some(json!({
                    "task_id": task_id,
                    "passed": passed,
                    "command": command,
                    "attempts": attempts
                })),
            );
            return;
        }
        if passed {
            {
                let task = &mut self.tasks[idx];
                task.status = TaskStatus::Done;
                if task.note.is_none()
                    || task
                        .note
                        .as_deref()
                        .is_some_and(|n| n.starts_with("verifying ("))
                {
                    task.note = Some(format!("verified ({command})"));
                }
                task.updated_at = clock_now();
            }
            if let Some(tid) = &tab_id
                && let Some(tab) = self.tabs.iter_mut().find(|t| &t.id == tid)
                && tab.terminal.is_acp()
            {
                tab.terminal.transcript.push(TranscriptEntry {
                    at: clock_now(),
                    kind: TranscriptKind::System,
                    title: Some(format!("Verification passed: {command}")),
                    text: clamp_text(&capped_output, 400),
                    tone: Tone::Success,
                    status: Some("passed".into()),
                    call_id: None,
                });
            }
            self.log_activity(
                "verify",
                format!("Verification passed for '{title}' ({command})"),
                Tone::Success,
                tab_id,
                Some(task_id.to_string()),
            );
            self.notify_parent_if_needed(idx);
            self.schedule_dependents();
            self.persist_state(
                Some("task_verified"),
                Some(json!({"task_id": task_id, "passed": true, "command": command})),
            );
            return;
        }

        // Verification failed: retry automatically by feeding failure output
        // back to the live agent if retry budget allows.
        let tab_idx = tab_id
            .as_deref()
            .and_then(|tid| self.tabs.iter().position(|t| t.id == tid));
        let alive = tab_idx.is_some_and(|ti| self.tabs[ti].terminal.is_alive());
        // A plain shell cannot read feedback and fix anything: fail right away.
        if attempts <= max_retries
            && alive
            && let Some(ti) = tab_idx
            && !self.tabs[ti].terminal.is_bare_shell()
        {
            let tail: String = {
                let chars: Vec<char> = capped_output.chars().collect();
                let start = chars.len().saturating_sub(2000);
                chars[start..].iter().collect()
            };
            let feedback = format!(
                "[konsol verification failed (attempt {attempts}/{max_retries})]\nCommand: `{command}` (exit {})\nOutput:\n{tail}\n\nPlease fix the failures and re-verify (or call task_complete again once passing).",
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into())
            );
            if self.tab_awaits_user_choice(ti) {
                self.tasks[idx].wake_notices.push(feedback);
            } else {
                let _ = self.write_terminal(ti, &feedback, true);
            }
            let task = &mut self.tasks[idx];
            task.status = TaskStatus::Working;
            task.note = Some(format!(
                "verify failed (attempt {attempts}/{max_retries}); fixing"
            ));
            task.parent_notified = false;
            task.updated_at = clock_now();
            self.log_activity(
                "verify",
                format!("Verification failed for '{title}' — sent retry {attempts}/{max_retries}"),
                Tone::Warning,
                tab_id,
                Some(task_id.to_string()),
            );
            self.persist_state(
                Some("task_verify_retry"),
                Some(json!({"task_id": task_id, "attempt": attempts})),
            );
            return;
        }

        // Retries exhausted or process exited: mark task failed.
        {
            let task = &mut self.tasks[idx];
            task.status = TaskStatus::Failed;
            task.exit_code = exit_code;
            task.note = Some(format!("verification failed: {command}"));
            task.updated_at = clock_now();
        }
        self.log_activity(
            "verify",
            format!("Verification failed for '{title}' ({command})"),
            Tone::Danger,
            tab_id,
            Some(task_id.to_string()),
        );
        self.notify_parent_if_needed(idx);
        self.schedule_dependents();
        self.persist_state(
            Some("task_verified"),
            Some(json!({"task_id": task_id, "passed": false, "command": command})),
        );
    }

    /// Single completion gate used when a task attempts to reach `Done` (via
    /// `task_complete`, `task_set_status("done")`, PTY exit 0, or ACP exit 0).
    /// Returns `true` when an async verification gate was started instead of
    /// marking `Done` immediately.
    pub fn trigger_verify_gate_if_needed(&mut self, idx: usize) -> bool {
        let Some(task) = self.tasks.get(idx) else {
            return false;
        };
        if task.status == TaskStatus::Cancelled
            || task.permission_policy == PermissionPolicy::ReadOnly
        {
            return false;
        }
        if self.completion_gate_running(idx) {
            return true;
        }
        // Only a task that already passed its gate may skip it. A manual
        // `task_verify` pass does not count: files may have changed since.
        let already_done =
            task.status == TaskStatus::Done && task.verification.as_ref().is_some_and(|v| v.passed);
        if !self.cfg.auto_verify || already_done {
            return false;
        }
        let Some(cmd) = task.verify_cmd.clone() else {
            return false;
        };
        let attempts = task
            .verification
            .as_ref()
            .map(|v| v.attempts + 1)
            .unwrap_or(1);
        let task_id = task.id.clone();
        let title = task.title.clone();
        let tab_id = task.tab_id.clone();
        let cwd = PathBuf::from(&task.cwd);
        self.tasks[idx].verify_epoch = self.tasks[idx].verify_epoch.wrapping_add(1);
        let epoch = self.tasks[idx].verify_epoch;
        self.tasks[idx].status = TaskStatus::Working;
        self.tasks[idx].verifying = true;
        self.tasks[idx].note = Some(format!("verifying ({cmd})..."));
        self.tasks[idx].updated_at = clock_now();
        self.spawn_verification_gate(task_id.clone(), cwd, cmd.clone(), attempts, epoch, true);
        self.log_activity(
            "verify",
            format!("Running verification gate for '{title}': {cmd}"),
            Tone::Info,
            tab_id,
            Some(task_id),
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_verification_gate(
        &mut self,
        task_id: String,
        cwd: PathBuf,
        command: String,
        attempts: u32,
        epoch: u64,
        completion_gate: bool,
    ) {
        let signal_tx = self.signal_tx.clone();
        let shell = self.cfg.shell();
        let timeout = Duration::from_secs(self.cfg.verify_timeout_secs.max(1));
        let job_key = task_id.clone();
        let env = self.project_env_for(&cwd);
        let job = tokio::spawn(async move {
            let (passed, exit_code, output) =
                match run_bounded_shell(&shell, &command, &cwd, env, timeout).await {
                    Ok(out) => (
                        out.passed,
                        out.exit_code,
                        cap_verify_output(&out.output, 8192),
                    ),
                    Err(err) => (
                        false,
                        None,
                        format!("failed to run verification command: {err}"),
                    ),
                };
            let _ = signal_tx.send(AppSignal::VerificationFinished {
                task_id,
                command,
                passed,
                exit_code,
                output,
                attempts,
                epoch,
                completion_gate,
            });
        });
        let job = VerifyJob {
            abort: job.abort_handle(),
            completion_gate,
        };
        // Two runs in the same directory would disturb each other.
        if let Some(old) = self.verify_jobs.insert(job_key, job) {
            old.abort.abort();
        }
    }

    /// Whether the center pane currently shows this terminal.
    fn shows_terminal(&self, terminal_id: &str) -> bool {
        self.tab_in_front()
            && self
                .tabs
                .get(self.active)
                .is_some_and(|tab| tab.terminal.id == terminal_id)
    }

    /// Request a frame for new output: at once if it is visible, else with the
    /// next tick.
    fn output_arrived(&mut self, terminal_id: &str) {
        if self.shows_terminal(terminal_id) {
            self.needs_draw = true;
        } else {
            self.background_dirty = true;
        }
    }

    fn active_terminal_busy(&self) -> bool {
        self.tabs
            .get(self.active)
            .and_then(|tab| tab.terminal.handle.as_ref())
            .is_some_and(|h| h.runtime().idle_ms() < SHOWN_BUSY_MS)
    }

    /// An ACP agent in a tab without a task stopped working. Tasks are
    /// followed by their status.
    fn acp_tab_waits(&mut self, tag: &str, kind: crate::attention::AttentionKind, text: &str) {
        if let Some(tab) = self.tabs.iter().find(|t| t.terminal.id == tag)
            && tab.terminal.task_id.is_none()
        {
            let id = tab.id.clone();
            self.raise_attention(&id, kind, text);
        }
    }

    pub fn handle_acp_event(&mut self, event: AcpEvent) {
        match &event {
            AcpEvent::MessageChunk { tag, .. } | AcpEvent::ThoughtChunk { tag, .. } => {
                self.output_arrived(tag);
            }
            _ => self.needs_draw = true,
        }
        match event {
            AcpEvent::SessionReady {
                tag,
                session_id,
                agent_name,
                agent_version,
            } => {
                let mut tab_id = None;
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    tab.terminal.acp_session_id = Some(session_id.clone());
                    tab_id = Some(tab.id.clone());
                    let label = match (agent_name.as_deref(), agent_version.as_deref()) {
                        (Some(n), Some(v)) => format!("{n} {v}"),
                        (Some(n), None) => n.to_string(),
                        _ => tab.terminal.program_label.clone(),
                    };
                    tab.terminal.transcript.push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::System,
                        title: Some("ACP session ready".into()),
                        text: format!("{label} · session {session_id}"),
                        tone: Tone::Success,
                        status: Some("ready".into()),
                        call_id: None,
                    });
                }
                if let Some(task) = self
                    .tasks
                    .iter_mut()
                    .find(|t| t.terminal_id.as_deref() == Some(tag.as_str()))
                {
                    task.acp_session_id = Some(session_id.clone());
                    if task.status == TaskStatus::Starting {
                        task.status = TaskStatus::Working;
                    }
                    task.updated_at = clock_now();
                    let tid = task.id.clone();
                    self.log_activity(
                        "acp",
                        format!("ACP session ready: {session_id}"),
                        Tone::Success,
                        tab_id,
                        Some(tid),
                    );
                }
                self.persist_state(
                    Some("acp_session_ready"),
                    Some(json!({"terminal_id": tag, "session_id": session_id})),
                );
            }
            AcpEvent::SessionFailed { tag, error } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    tab.terminal.transcript.push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::Error,
                        title: Some("ACP handshake failed".into()),
                        text: error.clone(),
                        tone: Tone::Danger,
                        status: Some("failed".into()),
                        call_id: None,
                    });
                }
                if let Some(idx) = self
                    .tasks
                    .iter()
                    .position(|t| t.terminal_id.as_deref() == Some(tag.as_str()))
                {
                    self.tasks[idx].status = TaskStatus::Failed;
                    self.tasks[idx].note = Some(clamp_text(&error, 160));
                    self.tasks[idx].updated_at = clock_now();
                    self.notify_parent_if_needed(idx);
                    self.schedule_dependents();
                }
                self.toast(
                    format!("ACP failed: {}", clamp_text(&error, 60)),
                    Tone::Danger,
                );
            }
            AcpEvent::MessageChunk { tag, text } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    if let Some(last) = tab.terminal.transcript.last_mut()
                        && last.kind == TranscriptKind::Message
                    {
                        last.text.push_str(&text);
                    } else {
                        tab.terminal.transcript.push(TranscriptEntry {
                            at: clock_now(),
                            kind: TranscriptKind::Message,
                            title: None,
                            text,
                            tone: Tone::Neutral,
                            status: None,
                            call_id: None,
                        });
                    }
                }
            }
            AcpEvent::ThoughtChunk { tag, text } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    if let Some(last) = tab.terminal.transcript.last_mut()
                        && last.kind == TranscriptKind::Thought
                    {
                        last.text.push_str(&text);
                    } else {
                        tab.terminal.transcript.push(TranscriptEntry {
                            at: clock_now(),
                            kind: TranscriptKind::Thought,
                            title: None,
                            text,
                            tone: Tone::Muted,
                            status: None,
                            call_id: None,
                        });
                    }
                }
            }
            AcpEvent::ToolCall {
                tag,
                call_id,
                title,
                kind,
                status,
                detail,
                path,
            } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    let body = match (&path, &detail) {
                        (Some(p), Some(d)) => format!("{p} — {d}"),
                        (Some(p), None) => p.clone(),
                        (None, Some(d)) => d.clone(),
                        (None, None) => kind.clone(),
                    };
                    let tone = match status.as_str() {
                        "completed" => Tone::Success,
                        "failed" | "error" => Tone::Danger,
                        _ => Tone::Info,
                    };
                    if let Some(existing) = tab
                        .terminal
                        .transcript
                        .find_last_mut(|e| e.call_id.as_deref() == Some(call_id.as_str()))
                    {
                        existing.status = Some(status);
                        existing.tone = tone;
                        if !body.is_empty() {
                            existing.text = body;
                        }
                    } else {
                        tab.terminal.transcript.push(TranscriptEntry {
                            at: clock_now(),
                            kind: TranscriptKind::ToolCall,
                            title: Some(title),
                            text: body,
                            tone,
                            status: Some(status),
                            call_id: Some(call_id),
                        });
                    }
                }
            }
            AcpEvent::Plan { tag, entries } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    let text = entries
                        .iter()
                        .map(|(c, s)| format!("[{s}] {c}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    tab.terminal.transcript.push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::System,
                        title: Some("Plan".into()),
                        text,
                        tone: Tone::Info,
                        status: None,
                        call_id: None,
                    });
                }
            }
            AcpEvent::PermissionRequested {
                tag,
                session_id,
                tool_name,
                title,
                detail,
                path,
                kind,
                options,
                reply,
            } => {
                self.handle_acp_permission(
                    tag, session_id, tool_name, title, detail, path, kind, options, reply,
                );
            }
            AcpEvent::PromptCompleted { tag, stop_reason } => {
                self.acp_tab_waits(&tag, crate::attention::AttentionKind::Done, "");
                if let Some(i) = self.tabs.iter().position(|t| t.terminal.id == tag) {
                    self.checkpoint_after_turn(i);
                }
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    tab.terminal.transcript.push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::System,
                        title: Some("Turn complete".into()),
                        text: format!("stopReason: {stop_reason}"),
                        tone: if stop_reason == "cancelled" {
                            Tone::Warning
                        } else {
                            Tone::Success
                        },
                        status: Some(stop_reason.clone()),
                        call_id: None,
                    });
                }
                if let Some(idx) = self
                    .tasks
                    .iter()
                    .position(|t| t.terminal_id.as_deref() == Some(tag.as_str()))
                {
                    if self.tasks[idx].status.is_terminal() {
                        return;
                    }
                    // More queued ACP prompts are still pending: this was only
                    // an intermediate turn, do not mark Waiting/Done or run
                    // verify_cmd until the final prompt in the queue finishes.
                    if self
                        .tabs
                        .iter()
                        .find(|t| t.terminal.id == tag)
                        .and_then(|t| t.terminal.acp.as_ref())
                        .is_some_and(|acp| acp.is_busy())
                    {
                        return;
                    }
                    let has_queued = !self.tasks[idx].queue.is_empty();
                    let has_completion = self.tasks[idx].completion.is_some();
                    if !has_queued
                        && stop_reason != "cancelled"
                        && has_completion
                        && self.trigger_verify_gate_if_needed(idx)
                    {
                        self.persist_state(
                            Some("acp_turn_verifying"),
                            Some(
                                json!({"task_id": self.tasks[idx].id, "stop_reason": stop_reason}),
                            ),
                        );
                        return;
                    }
                    let (needs_input, terminal_now) = {
                        let task = &mut self.tasks[idx];
                        if stop_reason == "cancelled" {
                            task.status = TaskStatus::Waiting;
                            task.note = Some("turn cancelled".into());
                            (false, false)
                        } else if task.completion.is_some() {
                            task.status = TaskStatus::Done;
                            task.note = Some("completed".into());
                            (false, true)
                        } else {
                            // ACP turns only complete a task via task_complete;
                            // silently finishing a turn must not mark Done or
                            // trigger verify_cmd.
                            task.status = TaskStatus::Waiting;
                            task.note = Some("turn complete — waiting for task_complete".into());
                            (true, false)
                        }
                    };
                    if needs_input {
                        self.notify_parent_needs_input(
                            idx,
                            "turn ended without task_complete (awaiting agent input)",
                        );
                    }
                    if terminal_now {
                        self.notify_parent_if_needed(idx);
                        self.schedule_dependents();
                    }
                    self.persist_state(
                        Some("acp_turn_complete"),
                        Some(json!({"task_id": self.tasks[idx].id, "stop_reason": stop_reason})),
                    );
                }
            }
            AcpEvent::PromptFailed { tag, error } => {
                self.acp_tab_waits(&tag, crate::attention::AttentionKind::Failed, &error);
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    tab.terminal.transcript.push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::Error,
                        title: Some("Prompt failed".into()),
                        text: error.clone(),
                        tone: Tone::Danger,
                        status: Some("error".into()),
                        call_id: None,
                    });
                }
                if let Some(idx) = self
                    .tasks
                    .iter()
                    .position(|t| t.terminal_id.as_deref() == Some(tag.as_str()))
                    && !self.tasks[idx].status.is_terminal()
                {
                    self.tasks[idx].status = TaskStatus::Failed;
                    self.tasks[idx].note = Some(clamp_text(&error, 160));
                    self.tasks[idx].updated_at = clock_now();
                    self.notify_parent_if_needed(idx);
                    self.schedule_dependents();
                }
            }
            AcpEvent::Notice { tag, text } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.terminal.id == tag) {
                    tab.terminal.transcript.push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::System,
                        title: Some("Agent settings".into()),
                        text,
                        tone: Tone::Warning,
                        status: None,
                        call_id: None,
                    });
                }
            }
            AcpEvent::Stderr { tag, line } => {
                tracing::debug!("acp[{tag}] stderr: {line}");
            }
            AcpEvent::Exited {
                tag,
                exit_code,
                success,
            } => {
                if let Some(idx) = self
                    .tasks
                    .iter()
                    .position(|t| t.terminal_id.as_deref() == Some(tag.as_str()))
                {
                    if !self.tasks[idx].status.is_terminal() {
                        if self.completion_gate_running(idx) {
                            self.tasks[idx].exit_code = exit_code;
                            return;
                        }
                        if success && self.trigger_verify_gate_if_needed(idx) {
                            self.tasks[idx].exit_code = exit_code;
                            self.persist_state(
                                Some("acp_exited_verifying"),
                                Some(json!({"terminal_id": tag})),
                            );
                            return;
                        }
                        self.stop_verification(idx);
                        let status = if success {
                            TaskStatus::Done
                        } else if exit_code == Some(130) {
                            TaskStatus::Cancelled
                        } else {
                            TaskStatus::Failed
                        };
                        self.tasks[idx].status = status;
                        self.tasks[idx].exit_code = exit_code;
                        self.tasks[idx].updated_at = clock_now();
                        let title = self.tasks[idx].title.clone();
                        let tid = self.tasks[idx].id.clone();
                        self.log_activity(
                            "acp",
                            format!("ACP task '{}' exited ({})", title, status.label()),
                            status.tone(),
                            self.tasks[idx].tab_id.clone(),
                            Some(tid),
                        );
                    }
                    self.notify_parent_if_needed(idx);
                    self.schedule_dependents();
                    self.persist_state(Some("acp_exited"), Some(json!({"terminal_id": tag})));
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_acp_permission(
        &mut self,
        tag: String,
        session_id: String,
        tool_name: String,
        title: String,
        detail: Option<String>,
        path: Option<String>,
        kind: String,
        options: Vec<PermissionOption>,
        reply: oneshot::Sender<AcpPermissionOutcome>,
    ) {
        let Some(tab_idx) = self.tabs.iter().position(|t| t.terminal.id == tag) else {
            let _ = reply.send(AcpPermissionOutcome::Cancelled);
            return;
        };
        let tab_id = self.tabs[tab_idx].id.clone();
        let tab_cwd = self.tabs[tab_idx].workspace.clone();
        let task_idx = self
            .tasks
            .iter()
            .position(|t| t.terminal_id.as_deref() == Some(tag.as_str()));
        let task_id = task_idx.map(|i| self.tasks[i].id.clone());
        let base_policy = task_idx
            .map(|i| self.tasks[i].permission_policy)
            .unwrap_or(self.cfg.default_permission_policy);
        let policy = self.effective_permission_policy(base_policy);
        let scope = task_idx.and_then(|i| self.tasks[i].scope.clone());
        let worktree_root = task_idx
            .and_then(|i| self.tasks[i].worktree.as_ref())
            .map(|w| PathBuf::from(&w.path))
            .unwrap_or(tab_cwd);

        let is_read_only_op = matches!(
            kind.to_ascii_lowercase().as_str(),
            "read" | "search" | "fetch" | "think"
        );
        let always_key = format!("{kind}:{tool_name}");
        let remembered_always = self.cfg.always_allow_rules.contains(&always_key)
            || task_id.as_deref().is_some_and(|tid| {
                self.allowed_always
                    .get(tid)
                    .is_some_and(|set| set.contains(&always_key))
            });

        let destructive_cmd = permission_command_is_critical(detail.as_deref());
        let path_in_bounds = path
            .as_deref()
            .is_none_or(|p| permission_path_in_bounds(&worktree_root, p, scope.as_ref()));

        enum PolicyVerdict {
            Allow,
            Reject,
            Ask,
        }

        let safe_in_bounds = path_in_bounds && !destructive_cmd;
        let verdict = if base_policy == PermissionPolicy::ReadOnly {
            // ReadOnly is evaluated first and can never be bypassed by any
            // remembered Always Allow rule.
            if is_read_only_op {
                PolicyVerdict::Allow
            } else {
                PolicyVerdict::Reject
            }
        } else if remembered_always && safe_in_bounds {
            // Coarse kind:tool rules apply only to safe, in-bounds requests;
            // critical commands and out-of-scope paths always ask again.
            PolicyVerdict::Allow
        } else if self.cfg.auto_mode && base_policy != PermissionPolicy::AutoAll {
            // Auto mode approves ordinary work automatically, including safe
            // commands like `rm -rf /tmp/...`. Critical operations (home/root
            // deletion, git push, sudo, production deploys) and out-of-scope
            // paths still require an explicit Allow / Always Allow decision.
            if is_read_only_op || safe_in_bounds {
                PolicyVerdict::Allow
            } else {
                PolicyVerdict::Ask
            }
        } else {
            match policy {
                PermissionPolicy::AutoAll => PolicyVerdict::Allow,
                PermissionPolicy::ReadOnly => {
                    if is_read_only_op {
                        PolicyVerdict::Allow
                    } else {
                        PolicyVerdict::Reject
                    }
                }
                PermissionPolicy::AutoInWorktree => {
                    if is_read_only_op || safe_in_bounds {
                        PolicyVerdict::Allow
                    } else {
                        PolicyVerdict::Ask
                    }
                }
                PermissionPolicy::AskUser => PolicyVerdict::Ask,
            }
        };

        let perm_id = self.next_id("perm");
        let now = clock_now();

        match verdict {
            PolicyVerdict::Allow => {
                let outcome = pick_allow_option(&options, false);
                let _ = reply.send(outcome);
                let rec = PermissionRequestRecord {
                    id: perm_id.clone(),
                    task_id: task_id.clone(),
                    tab_id: tab_id.clone(),
                    session_id,
                    tool_name,
                    title: title.clone(),
                    detail,
                    path,
                    kind,
                    options,
                    status: PermissionStatus::AutoApproved,
                    created_at: now.clone(),
                    resolved_at: Some(now),
                };
                self.permissions.push(rec);
                self.tabs[tab_idx]
                    .terminal
                    .transcript
                    .push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::Permission,
                        title: Some(title),
                        text: format!("Auto-approved by policy ({})", policy.as_str()),
                        tone: Tone::Success,
                        status: Some("auto_approved".into()),
                        call_id: Some(perm_id),
                    });
            }
            PolicyVerdict::Reject => {
                let outcome = pick_reject_option(&options);
                let _ = reply.send(outcome);
                let rec = PermissionRequestRecord {
                    id: perm_id.clone(),
                    task_id: task_id.clone(),
                    tab_id: tab_id.clone(),
                    session_id,
                    tool_name,
                    title: title.clone(),
                    detail,
                    path,
                    kind,
                    options,
                    status: PermissionStatus::Rejected,
                    created_at: now.clone(),
                    resolved_at: Some(now),
                };
                self.permissions.push(rec);
                self.tabs[tab_idx]
                    .terminal
                    .transcript
                    .push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::Permission,
                        title: Some(title.clone()),
                        text: format!("Blocked by policy ({})", policy.as_str()),
                        tone: Tone::Danger,
                        status: Some("rejected".into()),
                        call_id: Some(perm_id),
                    });
                self.log_activity(
                    "permission",
                    format!("Policy blocked '{title}'"),
                    Tone::Warning,
                    Some(tab_id),
                    task_id,
                );
            }
            PolicyVerdict::Ask => {
                let rec = PermissionRequestRecord {
                    id: perm_id.clone(),
                    task_id: task_id.clone(),
                    tab_id: tab_id.clone(),
                    session_id,
                    tool_name,
                    title: title.clone(),
                    detail: detail.clone(),
                    path: path.clone(),
                    kind,
                    options: options.clone(),
                    status: PermissionStatus::Pending,
                    created_at: now,
                    resolved_at: None,
                };
                self.permissions.push(rec);
                self.permission_waiters
                    .insert(perm_id.clone(), (options, reply));
                let body = match (&path, &detail) {
                    (Some(p), Some(d)) => format!("{p} — {d}"),
                    (Some(p), None) => p.clone(),
                    (None, Some(d)) => d.clone(),
                    (None, None) => "Awaiting approval".to_string(),
                };
                self.tabs[tab_idx]
                    .terminal
                    .transcript
                    .push(TranscriptEntry {
                        at: clock_now(),
                        kind: TranscriptKind::Permission,
                        title: Some(title.clone()),
                        text: format!("{body} (id: {perm_id})"),
                        tone: Tone::Warning,
                        status: Some("pending".into()),
                        call_id: Some(perm_id.clone()),
                    });
                if let Some(ti) = task_idx {
                    self.tasks[ti].status = TaskStatus::Waiting;
                    self.tasks[ti].note = Some(format!("awaiting approval: {title}"));
                    self.tasks[ti].updated_at = clock_now();
                    self.notify_parent_needs_input(
                        ti,
                        &format!("awaiting permission approval: {title}"),
                    );
                }
                self.sync_permission_widget(tab_idx);
                self.raise_attention(&tab_id, crate::attention::AttentionKind::Asks, &title);
                self.toast(
                    format!("Approval needed: {}", clamp_text(&title, 40)),
                    Tone::Warning,
                );
                self.log_activity(
                    "permission",
                    format!("Approval needed ({perm_id}): {title}"),
                    Tone::Warning,
                    Some(tab_id),
                    task_id,
                );
            }
        }
    }

    /// Whether a pending request is eligible for a persistent coarse
    /// Always Allow rule: never ReadOnly, never critical commands, and path
    /// requests must be inside the task/worktree scope.
    fn permission_always_allow_allowed(&self, p: &PermissionRequestRecord) -> bool {
        let task = p
            .task_id
            .as_deref()
            .and_then(|tid| self.tasks.iter().find(|t| t.id == tid));
        let base_policy = task
            .map(|t| t.permission_policy)
            .unwrap_or(self.cfg.default_permission_policy);
        if base_policy == PermissionPolicy::ReadOnly {
            return false;
        }
        if permission_command_is_critical(p.detail.as_deref()) {
            return false;
        }
        if let Some(raw_path) = p.path.as_deref() {
            let root = task
                .and_then(|t| t.worktree.as_ref())
                .map(|w| PathBuf::from(&w.path))
                .or_else(|| task.map(|t| PathBuf::from(&t.cwd)))
                .or_else(|| {
                    self.tabs
                        .iter()
                        .find(|tb| tb.id == p.tab_id)
                        .map(|tb| tb.workspace.clone())
                })
                .unwrap_or_else(|| self.cwd.clone());
            let scope = task.and_then(|t| t.scope.clone());
            if !permission_path_in_bounds(&root, raw_path, scope.as_ref()) {
                return false;
            }
        }
        true
    }

    pub fn resolve_permission(
        &mut self,
        request_id: &str,
        decision: PermissionDecision,
    ) -> Result<Value, CommandError> {
        let idx = self
            .permissions
            .iter()
            .position(|p| p.id == request_id)
            .ok_or_else(|| {
                CommandError::new(format!("permission request '{request_id}' not found"))
            })?;
        if !self.permissions[idx].status.is_pending() {
            return Err(CommandError::new(format!(
                "permission request '{request_id}' is already resolved"
            )));
        }
        let (tab_id, task_id, always_key, title, always_rule_allowed) = {
            let p = &self.permissions[idx];
            (
                p.tab_id.clone(),
                p.task_id.clone(),
                format!("{}:{}", p.kind, p.tool_name),
                p.title.clone(),
                self.permission_always_allow_allowed(p),
            )
        };
        if let Some((options, reply)) = self.permission_waiters.remove(request_id) {
            let can_persist_always =
                decision == PermissionDecision::AllowAlways && always_rule_allowed;
            let outcome = match decision {
                PermissionDecision::AllowOnce => pick_allow_option(&options, false),
                // For critical/out-of-bounds requests never select the ACP
                // agent's allow_always option; approve only this turn.
                PermissionDecision::AllowAlways if can_persist_always => {
                    pick_allow_option(&options, true)
                }
                PermissionDecision::AllowAlways => {
                    let has_one_shot = options
                        .iter()
                        .any(|o| o.kind.starts_with("allow") && !o.kind.contains("always"));
                    if has_one_shot {
                        pick_allow_option(&options, false)
                    } else {
                        pick_reject_option(&options)
                    }
                }
                PermissionDecision::Reject => pick_reject_option(&options),
            };
            let _ = reply.send(outcome);
        }
        if decision == PermissionDecision::AllowAlways && always_rule_allowed {
            if let Some(tid) = &task_id {
                self.allowed_always
                    .entry(tid.clone())
                    .or_default()
                    .insert(always_key.clone());
            }
            if !self.cfg.always_allow_rules.contains(&always_key) {
                self.cfg.always_allow_rules.push(always_key);
                self.persist_config();
            }
        } else if decision == PermissionDecision::AllowAlways {
            self.toast(
                "Critical or out-of-bounds request approved once; Always Allow rule was not saved",
                Tone::Warning,
            );
        }
        let new_status = match decision {
            PermissionDecision::AllowOnce | PermissionDecision::AllowAlways => {
                PermissionStatus::Approved
            }
            PermissionDecision::Reject => PermissionStatus::Rejected,
        };
        {
            let p = &mut self.permissions[idx];
            p.status = new_status;
            p.resolved_at = Some(clock_now());
        }
        if let Some(tab_idx) = self.tabs.iter().position(|t| t.id == tab_id) {
            if let Some(entry) = self.tabs[tab_idx]
                .terminal
                .transcript
                .find_last_mut(|e| e.call_id.as_deref() == Some(request_id))
            {
                entry.status = Some(decision.as_str().to_string());
                entry.tone = if decision == PermissionDecision::Reject {
                    Tone::Danger
                } else {
                    Tone::Success
                };
            }
            self.sync_permission_widget(tab_idx);
        }
        if let Some(tid) = &task_id
            && let Some(task) = self.tasks.iter_mut().find(|t| &t.id == tid)
            && !task.status.is_terminal()
        {
            task.status = TaskStatus::Working;
            task.note = None;
            task.parent_needs_input_notified = false;
            task.updated_at = clock_now();
        }
        self.log_activity(
            "permission",
            format!("Permission {request_id} ({title}) -> {}", decision.as_str()),
            if decision == PermissionDecision::Reject {
                Tone::Warning
            } else {
                Tone::Success
            },
            Some(tab_id),
            task_id,
        );
        self.persist_state(
            Some("permission_resolved"),
            Some(json!({"request_id": request_id, "decision": decision.as_str()})),
        );
        Ok(json!({
            "resolved": true,
            "request": self.permissions[idx].clone(),
            "decision": decision.as_str(),
        }))
    }

    fn sync_permission_widget(&mut self, tab_idx: usize) {
        let Some(tab_id) = self.tabs.get(tab_idx).map(|t| t.id.clone()) else {
            return;
        };
        let widget_id = format!("konsol-approvals-{tab_id}");
        let pending: Vec<PermissionRequestRecord> = self
            .permissions
            .iter()
            .filter(|p| p.tab_id == tab_id && p.status.is_pending())
            .cloned()
            .collect();
        self.tabs[tab_idx]
            .right
            .widgets
            .retain(|w| w.id.as_deref() != Some(widget_id.as_str()));
        if pending.is_empty() {
            return;
        }
        let always_allowed: Vec<(PermissionRequestRecord, bool)> = pending
            .iter()
            .map(|p| (p.clone(), self.permission_always_allow_allowed(p)))
            .collect();
        let mut buttons = Vec::new();
        for (p, allow_always) in always_allowed.into_iter().take(5) {
            buttons.push(Button {
                id: Some(format!("perm-allow-{}", p.id)),
                label: format!("Allow: {}", clamp_text(&p.title, 28)),
                description: p.path.clone().or_else(|| p.detail.clone()),
                tone: Some(Tone::Success),
                action: ActionSpec::PermissionRespond {
                    request_id: p.id.clone(),
                    decision: PermissionDecision::AllowOnce,
                },
            });
            if allow_always {
                buttons.push(Button {
                    id: Some(format!("perm-always-{}", p.id)),
                    label: format!("Always Allow: {}", clamp_text(&p.title, 22)),
                    description: p
                        .detail
                        .clone()
                        .or_else(|| p.path.clone())
                        .or_else(|| Some("Save rule for safe in-bounds calls".to_string())),
                    tone: Some(Tone::Success),
                    action: ActionSpec::PermissionRespond {
                        request_id: p.id.clone(),
                        decision: PermissionDecision::AllowAlways,
                    },
                });
            }
            buttons.push(Button {
                id: Some(format!("perm-reject-{}", p.id)),
                label: format!("Reject: {}", clamp_text(&p.title, 26)),
                description: None,
                tone: Some(Tone::Danger),
                action: ActionSpec::PermissionRespond {
                    request_id: p.id.clone(),
                    decision: PermissionDecision::Reject,
                },
            });
        }
        let widget = Widget {
            id: Some(widget_id),
            title: Some(format!("Approvals ({})", pending.len())),
            subtitle: Some("ACP permission requests".to_string()),
            body: WidgetBody::Actions { buttons },
        };
        if let Ok(norm) = self.normalize_widget(widget) {
            self.tabs[tab_idx].right.widgets.insert(0, norm);
        }
    }

    fn unique_tab_title(&self, exclude_idx: usize, base: &str) -> String {
        let mut candidate = base.to_string();
        let mut n = 1usize;
        while self
            .tabs
            .iter()
            .enumerate()
            .any(|(i, t)| i != exclude_idx && t.title == candidate)
        {
            n += 1;
            candidate = format!("{base} {n}");
        }
        candidate
    }

    pub(crate) fn apply_tab_cwd(&mut self, idx: usize, cwd: PathBuf) {
        let Some(tab) = self.tabs.get(idx) else {
            return;
        };
        let cwd_changed = tab.workspace != cwd;
        let is_user_shell = tab.terminal.task_id.is_none() && tab.terminal.handle.is_some();
        let custom_title = tab.custom_title;
        let agent_title_active = tab.agent_title_active;
        if cwd_changed {
            let disp = display_path(&cwd);
            let tab_mut = &mut self.tabs[idx];
            tab_mut.workspace = cwd.clone();
            self.state_dirty = true;
            let tab_mut = &mut self.tabs[idx];
            tab_mut.workspace_display = disp;
            if is_user_shell {
                tab_mut.agent_title_active = false;
            }
            self.needs_draw = true;
        }
        if is_user_shell && !custom_title && (!agent_title_active || cwd_changed) {
            let base = folder_title_for_cwd(&cwd);
            let next_title = self.unique_tab_title(idx, &base);
            if self.tabs[idx].title != next_title {
                self.tabs[idx].title = next_title;
                self.needs_draw = true;
            }
        }
    }

    pub fn handle_terminal_event(&mut self, event: TerminalEvent) {
        match &event {
            TerminalEvent::Output { terminal_id } => self.output_arrived(terminal_id),
            _ => self.needs_draw = true,
        }
        match event {
            TerminalEvent::Output { .. } => {}
            TerminalEvent::CwdChanged { terminal_id, cwd } => {
                if let Some(idx) = self.tabs.iter().position(|t| t.terminal.id == terminal_id) {
                    self.tabs[idx].cwd_from_osc7 = true;
                    self.apply_tab_cwd(idx, cwd);
                }
            }
            TerminalEvent::TitleChanged { terminal_id, title } => {
                if let Some(idx) = self.tabs.iter().position(|t| t.terminal.id == terminal_id) {
                    let tab = &self.tabs[idx];
                    if !tab.custom_title && tab.terminal.task_id.is_none() {
                        let clean = clamp_text(title.trim(), 80);
                        if clean.is_empty() || is_generic_shell_title(&clean, &tab.workspace) {
                            let base = folder_title_for_cwd(&tab.workspace);
                            let next_title = self.unique_tab_title(idx, &base);
                            let tab_mut = &mut self.tabs[idx];
                            tab_mut.agent_title_active = false;
                            if tab_mut.title != next_title {
                                tab_mut.title = next_title;
                                self.needs_draw = true;
                            }
                        } else {
                            let tab_mut = &mut self.tabs[idx];
                            tab_mut.agent_title_active = true;
                            if tab_mut.title != clean {
                                tab_mut.title = clean;
                                self.needs_draw = true;
                            }
                        }
                    }
                }
            }
            TerminalEvent::CommandState { terminal_id, ended } => {
                self.command_state(&terminal_id, ended);
            }
            TerminalEvent::ClipboardCopy { text, .. } => {
                self.copy_text_to_clipboard(&text);
            }
            TerminalEvent::Exited {
                terminal_id,
                exit_code,
                success,
            } => {
                if let Some(idx) = self
                    .tasks
                    .iter()
                    .position(|t| t.terminal_id.as_deref() == Some(terminal_id.as_str()))
                {
                    if !self.tasks[idx].status.is_terminal() {
                        if self.completion_gate_running(idx)
                            || (success && self.trigger_verify_gate_if_needed(idx))
                        {
                            self.tasks[idx].exit_code = exit_code;
                        } else {
                            self.stop_verification(idx);
                            let status = if success {
                                TaskStatus::Done
                            } else if exit_code == Some(130) {
                                TaskStatus::Cancelled
                            } else {
                                TaskStatus::Failed
                            };
                            let (title, task_id) = {
                                let task = &mut self.tasks[idx];
                                task.status = status;
                                task.exit_code = exit_code;
                                task.updated_at = clock_now();
                                (task.title.clone(), task.id.clone())
                            };
                            let (message, tone) = match status {
                                TaskStatus::Done => {
                                    (format!("Task finished: {title}"), Tone::Success)
                                }
                                TaskStatus::Cancelled => {
                                    (format!("Task stopped: {title}"), Tone::Muted)
                                }
                                _ => (
                                    format!(
                                        "Task failed (exit {}): {title}",
                                        exit_code
                                            .map(|c| c.to_string())
                                            .unwrap_or_else(|| "?".into())
                                    ),
                                    Tone::Danger,
                                ),
                            };
                            self.log_activity("task", message, tone, None, Some(task_id));
                        }
                    }
                    if !self.tasks[idx].verifying {
                        self.notify_parent_if_needed(idx);
                        self.schedule_dependents();
                    }
                    self.persist_state(
                        Some("task_exited"),
                        Some(json!({"task_id": self.tasks[idx].id, "exit_code": exit_code})),
                    );
                }
                // Close the tab when its process exits, depending on the
                // configured policy: user shells close by default; task tabs
                // stay open for review unless `close_task_tabs_on_exit` is set.
                if let Some(tab_idx) = self.tabs.iter().position(|t| t.terminal.id == terminal_id) {
                    let is_task_tab = self
                        .tasks
                        .iter()
                        .any(|t| t.terminal_id.as_deref() == Some(terminal_id.as_str()));
                    let is_remote = self.tabs[tab_idx].remote;
                    let close = if is_task_tab {
                        self.cfg.ui.close_task_tabs_on_exit
                    } else {
                        self.cfg.ui.close_shell_on_exit
                    };
                    if is_remote && !success {
                        // Keep failed SSH/SFTP tabs open so the user can read
                        // the connection error (and press any key / close x).
                        let title = self.tabs[tab_idx].title.clone();
                        self.toast(
                            format!(
                                "Remote '{title}' exited with error{}; tab kept open",
                                exit_code
                                    .map(|c| format!(" (code {c})"))
                                    .unwrap_or_default()
                            ),
                            Tone::Danger,
                        );
                    } else if close {
                        let title = self.tabs[tab_idx].title.clone();
                        match self.close_tab(tab_idx) {
                            Ok(_) => self.needs_draw = true,
                            Err(err) => self.toast(
                                format!("Could not close exited tab '{title}': {err}"),
                                Tone::Warning,
                            ),
                        }
                    }
                }
            }
        }
    }

    pub fn on_tick(&mut self) -> bool {
        self.tick_run_shells();
        self.settle_wheel();
        self.tick_updates();
        let now = Instant::now();
        if matches!(self.overlay, Some(Overlay::Usage))
            && !self.usage_loading
            && self
                .usage_last_refresh
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
        {
            self.request_usage_refresh(false);
        }
        let task_manager_open = matches!(self.overlay, Some(Overlay::TaskManager { .. }));
        let interval = if task_manager_open {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(5)
        };
        if (self.cfg.ui.show_system_stats || task_manager_open)
            && self.sys_stats_at.elapsed() >= interval
            && !self.sys_stats_pending
        {
            self.sys_stats_at = now;
            self.request_system_stats();
        }
        let before = self.toasts.len();
        self.toasts.retain(|t| t.expires > now);
        let mut changed = self.toasts.len() != before;
        changed |= std::mem::take(&mut self.background_dirty);
        changed |= self.active_terminal_busy() != self.shown_busy;
        let selected_tab = self.selection.is_some().then_some(self.active);
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            // Only while following the bottom, where nothing visible moves.
            if tab.terminal.transcript.len() > MAX_TRANSCRIPT_ENTRIES
                && tab.scrollback == 0
                && selected_tab != Some(i)
            {
                let excess = tab.terminal.transcript.len() - MAX_TRANSCRIPT_ENTRIES;
                tab.terminal
                    .transcript
                    .drop_oldest(excess + MAX_TRANSCRIPT_ENTRIES / 10);
                changed = true;
            }
        }

        self.setup_tabs
            .retain(|_, done| !crate::worktree_setup::setup_ended(done));
        let idle_after = self.cfg.idle_after_ms;
        let mut updates: Vec<(usize, TaskStatus, Option<Option<i32>>)> = Vec::new();
        for (i, task) in self.tasks.iter().enumerate() {
            if !matches!(task.status, TaskStatus::Working | TaskStatus::Starting) || task.verifying
            {
                continue;
            }
            let Some(tab) = task
                .tab_id
                .as_ref()
                .and_then(|id| self.tabs.iter().find(|t| &t.id == id))
            else {
                continue;
            };
            let Some(handle) = &tab.terminal.handle else {
                continue;
            };
            let rt = handle.runtime();
            if !rt.alive {
                let status = if rt.exit_code == Some(0) {
                    TaskStatus::Done
                } else if rt.exit_code == Some(130) {
                    TaskStatus::Cancelled
                } else {
                    TaskStatus::Failed
                };
                updates.push((i, status, Some(rt.exit_code)));
            } else if !self.setup_tabs.contains_key(&tab.id)
                && rt.idle_ms()
                    >= if self.hook_tabs.contains(&tab.id) {
                        // The agent says itself when a turn ends; silence only
                        // matters as a fallback for a lost report.
                        idle_after.max(HOOKED_IDLE_MS)
                    } else {
                        idle_after
                    }
                && matches!(task.status, TaskStatus::Working | TaskStatus::Starting)
            {
                updates.push((i, TaskStatus::Waiting, None));
            }
        }
        for (i, status, exit_code) in updates {
            let Some(task) = self.tasks.get(i) else {
                continue;
            };
            if task.status.is_terminal() || task.status == status || task.verifying {
                continue;
            }
            if status == TaskStatus::Done && self.trigger_verify_gate_if_needed(i) {
                if let Some(code) = exit_code {
                    self.tasks[i].exit_code = code;
                }
                changed = true;
                continue;
            }
            let task = &mut self.tasks[i];
            task.status = status;
            task.updated_at = clock_now();
            if let Some(code) = exit_code {
                task.exit_code = code;
            }
            let (title, task_id, exit_code) = (task.title.clone(), task.id.clone(), task.exit_code);
            changed = true;
            if status == TaskStatus::Failed
                && let Some(tab) = &self.tasks[i].tab_id
                && let Some(started) = self.resumed_tabs.remove(tab)
                && started.elapsed() < RESUME_FAILURE_WINDOW
            {
                // The old session is gone; the next start opens a new one.
                self.tasks[i].acp_session_id = None;
                self.log_activity(
                    "task",
                    format!(
                        "{title}: earlier session could not be resumed; start again for a new one"
                    ),
                    Tone::Warning,
                    None,
                    Some(task_id.clone()),
                );
            }
            match status {
                TaskStatus::Waiting => {
                    self.log_activity(
                        "task",
                        format!("Task waiting (idle): {title}"),
                        Tone::Warning,
                        None,
                        Some(task_id),
                    );
                    // A silent shell command is just busy, not asking anything.
                    if self.tasks[i].command.is_none() {
                        self.notify_parent_needs_input(i, "idle / waiting for input");
                    }
                }
                TaskStatus::Done => self.log_activity(
                    "task",
                    format!("Task finished: {title}"),
                    Tone::Success,
                    None,
                    Some(task_id),
                ),
                TaskStatus::Cancelled => self.log_activity(
                    "task",
                    format!("Task stopped: {title}"),
                    Tone::Muted,
                    None,
                    Some(task_id),
                ),
                TaskStatus::Failed => self.log_activity(
                    "task",
                    format!(
                        "Task failed (exit {}): {title}",
                        exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "?".into())
                    ),
                    Tone::Danger,
                    None,
                    Some(task_id),
                ),
                _ => {}
            }
        }

        // Deliver queued follow-up prompts / wake prompts once the target
        // terminal has been idle for `queue_idle_ms` (or ACP turn is idle).
        let queue_idle = self.cfg.queue_idle_ms;
        for i in 0..self.tasks.len() {
            let task = &self.tasks[i];
            if task.queue.is_empty() && task.wake_notices.is_empty() {
                continue;
            }
            if task.status == TaskStatus::Cancelled
                || (task.queue.is_empty() && task.status.is_terminal())
            {
                // Finished: the messages stay in the inbox, but a notice must
                // not reopen the task.
                self.tasks[i].wake_notices.clear();
                continue;
            }
            // Let a running gate finish first; its result decides what's next.
            if task.verifying {
                continue;
            }
            let Some(tab_idx) = task
                .tab_id
                .as_ref()
                .and_then(|tid| self.tabs.iter().position(|t| &t.id == tid))
            else {
                continue;
            };
            let terminal = &self.tabs[tab_idx].terminal;
            let idle = if let Some(acp) = &terminal.acp {
                acp.is_alive() && !acp.is_busy()
            } else if let Some(handle) = &terminal.handle {
                let rt = handle.runtime();
                rt.alive && rt.idle_ms() >= queue_idle
            } else {
                false
            };
            if !idle
                || self.setup_tabs.contains_key(&self.tabs[tab_idx].id)
                || self.tab_awaits_user_choice(tab_idx)
            {
                continue;
            }
            let is_work = !task.queue.is_empty();
            if !is_work && terminal.is_bare_shell() {
                // The text stays available in the inbox / task view.
                self.tasks[i].wake_notices.clear();
                continue;
            }
            let prompt = if is_work {
                task.queue[0].clone()
            } else {
                task.wake_notices.join("\n")
            };
            let (tab_id, title, task_id) =
                (task.tab_id.clone(), task.title.clone(), task.id.clone());
            if self.write_terminal(tab_idx, &prompt, true).is_ok() {
                if is_work {
                    self.tasks[i].queue.remove(0);
                    self.begin_turn(i);
                } else {
                    self.tasks[i].wake_notices.clear();
                    self.resume_turn(i);
                }
                self.log_activity(
                    "task",
                    format!("Delivered queued prompt to '{title}'"),
                    Tone::Info,
                    tab_id,
                    Some(task_id),
                );
                changed = true;
            }
        }

        // Announce results of delegated tasks to their parents and schedule DAG dependents.
        for i in 0..self.tasks.len() {
            if self.tasks[i].status.is_terminal() && !self.tasks[i].parent_notified {
                self.notify_parent_if_needed(i);
                changed = true;
            }
        }
        // Slots free up in many ways (tab closed, task idle, child queued), so
        // re-check on every tick while something is waiting.
        if self.tasks.iter().any(|t| t.pending_spec.is_some()) && self.schedule_dependents() {
            changed = true;
        }
        self.attention_tick();
        self.tick_extras();
        changed |= self.tick_editor();
        changed |= !self.pending_commands.is_empty();
        changed |= std::mem::take(&mut self.background_dirty);
        let working = self.cfg.features.keep_awake && self.agents_working();
        self.awake.update(self.cfg.features.keep_awake, working);
        if self.state_dirty {
            self.persist_state_now(None, None);
        }
        #[cfg(not(test))]
        if self.last_cwd_poll.elapsed() >= Duration::from_secs(4) {
            self.last_cwd_poll = Instant::now();
            // Only poll the visible shell tab, and skip it once the shell has
            // reported its cwd via OSC 7 (lsof on the parent PID conflicts with
            // subshell/ssh OSC 7 updates and caused title flicker).
            if let Some(tab) = self.tabs.get(self.active)
                && !tab.cwd_from_osc7
                && tab.terminal.task_id.is_none()
                && !tab.custom_title
                && let Some(handle) = &tab.terminal.handle
                && handle.is_alive()
                && let Some(pid) = handle.pid()
            {
                let tab_id = tab.id.clone();
                let tx = self.signal_tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Some(cwd) = konsol_term::process_cwd(pid) {
                        let _ = tx.send(AppSignal::ShellCwdUpdated { tab_id, cwd });
                    }
                });
            }
        }
        changed
    }

    /// Spawn a background best-effort system stats sample (non-blocking).
    pub fn request_system_stats(&mut self) {
        if self.sys_stats_pending {
            return;
        }
        self.sys_stats_pending = true;
        #[cfg(not(test))]
        {
            let tx = self.signal_tx.clone();
            std::thread::spawn(move || {
                let stats = crate::sysmon::collect();
                let _ = tx.send(AppSignal::SystemStats(Box::new(stats)));
            });
        }
        #[cfg(test)]
        {
            self.sys_stats_pending = false;
        }
    }

    pub fn task_manager_rows(&self) -> Vec<konsol_ui::model::TaskManagerRow> {
        let mut rows = Vec::new();
        for task in &self.tasks {
            let tab = task
                .tab_id
                .as_deref()
                .and_then(|tid| self.tabs.iter().find(|t| t.id == tid));
            let tab_alive = tab.is_some_and(|t| t.terminal.is_alive());
            if task.status.is_terminal() && !tab_alive {
                continue;
            }
            let pid = tab.and_then(|t| {
                t.terminal
                    .acp
                    .as_ref()
                    .and_then(|h| h.pid())
                    .or_else(|| t.terminal.handle.as_ref().and_then(|h| h.pid()))
            });
            let (cpu, ram) = if let Some(pid) = pid {
                let (cpu_pct, rss) = crate::sysmon::tree_usage(&self.sys_stats.processes, pid);
                (
                    format!("{:.0}%", cpu_pct.clamp(0.0, 999.0)),
                    crate::sysmon::format_bytes(rss),
                )
            } else {
                ("-".to_string(), "-".to_string())
            };
            rows.push(konsol_ui::model::TaskManagerRow {
                task_id: task.id.clone(),
                title: task.title.clone(),
                status: task.status.label().to_string(),
                status_tone: task.status.tone(),
                cpu,
                ram,
                pid,
            });
        }
        rows
    }

    pub(crate) fn is_non_shell_agent(&self, agent: Option<&str>) -> bool {
        let Some(name) = agent.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if name.eq_ignore_ascii_case("shell") {
            return false;
        }
        self.cfg
            .agents
            .get(name)
            .is_none_or(|preset| !preset.is_shell_like())
    }

    /// In Auto mode, watch a newly opened PTY agent tab during startup and
    /// automatically confirm interactive directory/folder trust prompts (Claude
    /// Code, Codex CLI, Gemini/Antigravity, OpenCode, etc.). Stops immediately
    /// if Auto mode is turned off while watching.
    pub(crate) fn spawn_auto_trust_watcher(&self, tab_idx: usize) {
        self.auto_mode_flag
            .store(self.cfg.auto_mode, Ordering::Relaxed);
        if !self.cfg.auto_mode {
            return;
        }
        let Some(tab) = self.tabs.get(tab_idx) else {
            return;
        };
        if !self.is_non_shell_agent(tab.terminal.agent.as_deref()) {
            return;
        }
        let Some(handle) = tab.terminal.handle.clone() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let signal_tx = self.signal_tx.clone();
        let auto_flag = self.auto_mode_flag.clone();
        let active = self.auto_trust_active.clone();
        let tab_id = tab.id.clone();
        {
            let mut guard = active.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.insert(tab_id.clone()) {
                return;
            }
        }
        let task_id = tab.terminal.task_id.clone();
        let title = tab.title.clone();
        rt.spawn(async move {
            let start = Instant::now();
            let max_watch = Duration::from_secs(20);
            let mut attempts = 0usize;
            let mut last_send: Option<Instant> = None;
            let mut confirmed = false;
            while handle.is_alive() && start.elapsed() < max_watch {
                if !auto_flag.load(Ordering::Relaxed) {
                    break;
                }
                let screen = handle.screen_text(false, 45);
                if crate::commands::is_folder_trust_screen(&screen) {
                    if attempts < 6
                        && last_send.is_none_or(|t| t.elapsed() >= TRUST_RESEND_INTERVAL)
                    {
                        let input = crate::commands::folder_trust_confirm_input(&screen, attempts);
                        if handle.write(&input).is_ok() {
                            confirmed = true;
                        }
                        attempts += 1;
                        last_send = Some(Instant::now());
                    }
                } else if confirmed {
                    let _ = signal_tx.send(AppSignal::TrustAutoConfirmed {
                        tab_id: tab_id.clone(),
                        task_id,
                        title,
                    });
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let mut guard = active.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&tab_id);
        });
    }

    /// Detect listening TCP servers / ports (e.g. `localhost:3000`) started by
    /// live Konsol agents or tabs, deduplicated per `(owning tab, port)`.
    pub fn spawned_task_rows(&self) -> Vec<konsol_ui::model::SpawnedTaskRow> {
        if self.sys_stats.listening_ports.is_empty() {
            return Vec::new();
        }
        struct LiveTabMeta {
            tab_id: String,
            task_id: Option<String>,
            owner_label: String,
            root_pid: Option<u32>,
            is_agent_tab: bool,
        }
        let live_tabs: Vec<LiveTabMeta> = self
            .tabs
            .iter()
            .filter(|t| t.terminal.is_alive())
            .map(|t| {
                let task_title = t
                    .terminal
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.tasks.iter().find(|task| task.id == tid))
                    .map(|task| task.title.clone());
                let root_pid = t
                    .terminal
                    .acp
                    .as_ref()
                    .and_then(|h| h.pid())
                    .or_else(|| t.terminal.handle.as_ref().and_then(|h| h.pid()));
                LiveTabMeta {
                    tab_id: t.id.clone(),
                    task_id: t.terminal.task_id.clone(),
                    owner_label: task_title.unwrap_or_else(|| t.title.clone()),
                    root_pid,
                    is_agent_tab: self.is_non_shell_agent(t.terminal.agent.as_deref()),
                }
            })
            .collect();
        if live_tabs.is_empty() {
            return Vec::new();
        }

        const AGENT_RUNTIME_BINS: &[&str] = &[
            "konsol",
            "opencode",
            "claude",
            "claude-agent-acp",
            "codex",
            "codex-acp",
            "agy",
        ];

        let self_pid = std::process::id();
        // Deduplicate by (owner_tab_id, port), keeping shallowest ancestor in process tree.
        let mut best: HashMap<(String, u16), (usize, u32, usize, &crate::sysmon::ListeningPort)> =
            HashMap::new();

        for listener in &self.sys_stats.listening_ports {
            if listener.pid <= 1 || listener.pid == self_pid {
                continue;
            }
            let proc_sample = self
                .sys_stats
                .processes
                .iter()
                .find(|p| p.pid == listener.pid);
            let bin_name = proc_sample
                .and_then(|p| p.command.split_whitespace().next())
                .map(crate::sysmon::basename)
                .filter(|s| !s.is_empty())
                .unwrap_or(listener.process_name.as_str())
                .to_ascii_lowercase();
            if AGENT_RUNTIME_BINS.iter().any(|b| *b == bin_name) {
                continue;
            }

            // 1. Primary: match via parent-child process tree of live tabs.
            let mut matched: Option<(usize, usize)> = None; // (tab_idx, depth)
            for (ti, tab) in live_tabs.iter().enumerate() {
                let Some(root_pid) = tab.root_pid else {
                    continue;
                };
                if let Some(depth) = crate::sysmon::depth_from_root(
                    &self.sys_stats.processes,
                    root_pid,
                    listener.pid,
                ) {
                    if depth == 0 && tab.is_agent_tab {
                        continue;
                    }
                    if matched.is_none_or(|(_, best_d)| depth < best_d) {
                        matched = Some((ti, depth));
                    }
                }
            }

            // 2. Fallback: detached/daemonized processes (`nohup ... &`, `setsid`)
            // inherit `KONSOL_TAB_ID` / `KONSOL_TASK_ID` even after reparenting to PID 1.
            if matched.is_none()
                && let Some(owner) = self.sys_stats.listener_owners.get(&listener.pid)
            {
                let by_tab = |t: &LiveTabMeta| Some(&t.tab_id) == owner.tab_id.as_ref();
                let by_task = |t: &LiveTabMeta| t.task_id.is_some() && t.task_id == owner.task_id;
                matched = live_tabs
                    .iter()
                    .position(by_tab)
                    .or_else(|| live_tabs.iter().position(by_task))
                    .map(|ti| (ti, usize::MAX));
            }

            let Some((ti, depth)) = matched else {
                continue;
            };
            let key = (live_tabs[ti].tab_id.clone(), listener.port);
            let replace = match best.get(&key) {
                None => true,
                Some(&(prev_depth, prev_pid, _, _)) => {
                    depth < prev_depth || (depth == prev_depth && listener.pid < prev_pid)
                }
            };
            if replace {
                best.insert(key, (depth, listener.pid, ti, listener));
            }
        }

        let mut entries: Vec<(u16, String, u32, konsol_ui::model::SpawnedTaskRow)> = best
            .into_values()
            .map(|(_, pid, ti, listener)| {
                let tab = &live_tabs[ti];
                let proc_sample = self.sys_stats.processes.iter().find(|p| p.pid == pid);
                let (cpu_pct, rss) = crate::sysmon::tree_usage(&self.sys_stats.processes, pid);
                let (cpu, ram) = if proc_sample.is_some() || rss > 0 || cpu_pct > 0.0 {
                    (
                        format!("{:.0}%", cpu_pct.clamp(0.0, 999.0)),
                        crate::sysmon::format_bytes(rss),
                    )
                } else {
                    ("-".to_string(), "-".to_string())
                };
                let cmd_str = proc_sample.map(|p| p.command.as_str()).unwrap_or("");
                let short_cmd = crate::sysmon::short_service_label(cmd_str, &listener.process_name);
                let detail = if short_cmd.is_empty() {
                    tab.owner_label.clone()
                } else {
                    format!("{short_cmd} ({})", tab.owner_label)
                };
                let row = konsol_ui::model::SpawnedTaskRow {
                    pid,
                    owner_tab_id: tab.tab_id.clone(),
                    owner_task_id: tab.task_id.clone(),
                    endpoint: listener.address.clone(),
                    detail,
                    status: "listening".to_string(),
                    status_tone: Tone::Success,
                    cpu,
                    ram,
                };
                (listener.port, tab.owner_label.clone(), pid, row)
            })
            .collect();
        entries.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        entries.into_iter().map(|(_, _, _, row)| row).collect()
    }

    pub fn task_manager_total_rows(&self) -> usize {
        self.task_manager_rows().len() + self.spawned_task_rows().len()
    }

    /// Jump to the tab owning an agent-started server/task from the Deployed Tasks overlay.
    pub fn open_spawned_task_tab(&mut self, tab_id: &str) {
        self.overlay = None;
        if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
            self.select_tab(idx);
        }
        self.needs_draw = true;
    }

    /// Stop an agent-started server/process (and its descendants) from the Deployed Tasks overlay
    /// without closing the parent agent tab.
    pub fn stop_spawned_task_from_manager(&mut self, pid: u32) {
        let Some(row) = self.spawned_task_rows().into_iter().find(|r| r.pid == pid) else {
            self.toast(format!("Process {pid} is no longer active"), Tone::Warning);
            self.request_system_stats();
            self.needs_draw = true;
            return;
        };
        let killed_pids = crate::sysmon::descendants(&self.sys_stats.processes, pid);
        let ok = crate::sysmon::kill_process_tree(&self.sys_stats.processes, pid);
        if ok {
            self.sys_stats
                .listening_ports
                .retain(|lp| lp.pid != pid && !killed_pids.contains(&lp.pid));
            self.toast(
                format!("Stopped {} (pid {pid})", row.endpoint),
                Tone::Warning,
            );
            self.log_activity(
                "task",
                format!("Stopped agent-started task {} (pid {pid})", row.endpoint),
                Tone::Warning,
                Some(row.owner_tab_id),
                row.owner_task_id,
            );
        } else {
            self.toast(
                format!("Could not stop {} (pid {pid})", row.endpoint),
                Tone::Danger,
            );
        }
        self.request_system_stats();
        self.needs_draw = true;
    }

    /// Installed agent presets (excluding the plain shell) that should appear
    /// in the Usage dialog.
    pub fn usage_targets(&self) -> Vec<usage::UsageTarget> {
        self.agent_names_ordered()
            .into_iter()
            .filter(|name| !name.eq_ignore_ascii_case("shell"))
            .filter_map(|name| {
                let agent = self.cfg.agents.get(&name)?;
                if agent.is_shell_like() {
                    return None;
                }
                let resolved = self.resolve_agent_command(&name, &agent.command);
                let installed = self.program_available(&resolved)
                    || agent
                        .acp_command
                        .as_deref()
                        .is_some_and(|cmd| self.program_available(cmd));
                if !installed {
                    return None;
                }
                Some(usage::UsageTarget {
                    id: name.clone(),
                    name: usage::display_name(&name),
                    family: self.agent_family(&name).to_string(),
                    env: agent.env.clone(),
                    command: resolved,
                })
            })
            .collect()
    }

    pub fn open_usage_dialog(&mut self) {
        self.overlay = Some(Overlay::Usage);
        self.overlay_scroll = 0;
        self.overlay_follow_focus = true;
        self.needs_draw = true;
        self.request_usage_refresh(false);
    }

    pub fn request_usage_refresh(&mut self, force: bool) {
        if self.usage_loading {
            return;
        }
        if !force
            && self
                .usage_last_refresh
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return;
        }
        #[cfg(not(test))]
        {
            let targets = self.usage_targets();
            self.usage_loading = true;
            let tx = self.signal_tx.clone();
            std::thread::spawn(move || {
                let snapshot = usage::collect(&targets);
                let _ = tx.send(AppSignal::UsageSnapshot(Box::new(snapshot)));
            });
            self.needs_draw = true;
        }
        #[cfg(test)]
        {
            self.usage_loading = false;
            self.usage_last_refresh = Some(Instant::now());
            let _ = force;
        }
    }

    pub fn toggle_feature(&mut self, feature: Feature) {
        let on = self.cfg.features.toggle(feature);
        self.persist_config();
        let state = if on { "ON" } else { "OFF" };
        self.toast(
            format!("{} {state}: {}", feature.label(), feature.describe(on)),
            Tone::Info,
        );
    }

    pub fn toggle_show_usage_button(&mut self) {
        let next = !self.cfg.ui.show_usage_button;
        self.cfg.ui.show_usage_button = next;
        self.persist_config();
        let note = if next {
            "Usage button ON — shown at the far right of the Action Ribbon"
        } else {
            "Usage button hidden (enable in Settings → Usage button)"
        };
        self.toast(note, Tone::Info);
        self.needs_draw = true;
    }

    pub fn open_task_manager(&mut self) {
        self.request_system_stats();
        self.overlay = Some(Overlay::TaskManager { selected: 0 });
    }

    pub fn toggle_show_system_stats(&mut self) {
        let next = !self.cfg.ui.show_system_stats;
        self.cfg.ui.show_system_stats = next;
        self.persist_config();
        if next {
            self.request_system_stats();
        }
        let note = if next {
            "System stats ON — showing CPU / RAM / GPU and task usage"
        } else {
            "System stats OFF"
        };
        self.toast(note, Tone::Info);
        self.needs_draw = true;
    }

    pub fn open_custom_dialog(&mut self, dialog_id: &str, origin_tab: Option<String>) {
        let Some(dialog) = self.custom_dialogs.get(dialog_id) else {
            self.toast(
                format!("Custom dialog '{dialog_id}' is not registered"),
                Tone::Warning,
            );
            return;
        };
        let values: Vec<String> = dialog.fields.iter().map(|f| f.default.clone()).collect();
        let cursors: Vec<usize> = values.iter().map(|v| v.chars().count()).collect();
        self.overlay = Some(Overlay::CustomDialog {
            dialog_id: dialog_id.to_string(),
            origin_tab,
            values,
            cursors,
            active_field: 0,
            error: None,
        });
        self.overlay_scroll = 0;
        self.overlay_follow_focus = true;
        self.needs_draw = true;
    }

    pub fn cmd_ui_register_dialog(
        &mut self,
        mut dialog: CustomDialog,
    ) -> Result<Value, CommandError> {
        if dialog.id.trim().is_empty() {
            dialog.id = self.next_id("dlg");
        }
        dialog.validate().map_err(CommandError::new)?;
        let id = dialog.id.clone();
        let title = dialog.title.clone();
        self.custom_dialogs.insert(id.clone(), dialog.clone());
        self.persist_state_now(
            Some("dialog_registered"),
            Some(json!({"id": id, "title": title})),
        );
        self.toast(format!("Custom dialog registered: {title}"), Tone::Info);
        self.needs_draw = true;
        Ok(json!({"ok": true, "dialog": dialog}))
    }

    pub fn cmd_ui_remove_dialog(&mut self, dialog_id: &str) -> Result<Value, CommandError> {
        let removed = self.custom_dialogs.remove(dialog_id).is_some();
        if removed {
            self.persist_state_now(Some("dialog_removed"), Some(json!({"id": dialog_id})));
            self.needs_draw = true;
        }
        Ok(json!({"ok": true, "removed": removed, "dialog_id": dialog_id}))
    }

    pub fn cmd_ui_open_dialog(&mut self, dialog_id: &str) -> Result<Value, CommandError> {
        if !self.custom_dialogs.contains_key(dialog_id) {
            return Err(CommandError::new(format!(
                "custom dialog '{dialog_id}' not found (register it with ui_register_dialog)"
            )));
        }
        if self.overlay.is_some() {
            return Err(CommandError::new(
                "cannot open a custom dialog while another overlay is active",
            ));
        }
        let origin_tab = self.tabs.get(self.active).map(|t| t.id.clone());
        self.open_custom_dialog(dialog_id, origin_tab);
        Ok(json!({"ok": true, "opened": dialog_id}))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_custom_dialog_button(
        &mut self,
        dialog_id: &str,
        button_index: usize,
        values: &[String],
        origin_tab: Option<String>,
        close: bool,
    ) {
        let Some(dialog) = self.custom_dialogs.get(dialog_id).cloned() else {
            self.toast("Custom dialog is no longer registered", Tone::Warning);
            self.overlay = None;
            return;
        };
        let Some(button) = dialog.buttons.get(button_index).cloned() else {
            return;
        };
        let action = substitute_dialog_action(&button.action, &dialog, values);
        if matches!(action, ActionSpec::PermissionRespond { .. }) {
            self.toast(
                "Custom dialog buttons cannot approve permissions",
                Tone::Danger,
            );
            return;
        }
        let critical_command = action_critical_command(&action);
        if critical_command {
            // Keyboard-driven activation happens after the overlay was taken
            // out of `self.overlay`; reconstruct the dialog state so Cancel
            // restores it (click activation still finds the live overlay).
            let restore = if matches!(self.overlay, Some(Overlay::CustomDialog { .. })) {
                self.overlay.clone().map(Box::new)
            } else {
                let cursors = values.iter().map(|v| v.chars().count()).collect();
                Some(Box::new(Overlay::CustomDialog {
                    dialog_id: dialog_id.to_string(),
                    origin_tab: origin_tab.clone(),
                    values: values.to_vec(),
                    cursors,
                    active_field: dialog.fields.len() + button_index,
                    error: None,
                }))
            };
            self.overlay = Some(Overlay::ConfirmDialogCommand {
                dialog_title: dialog.title.clone(),
                button_label: button.label.clone(),
                action,
                origin_tab,
                selected: 1,
                restore,
            });
            self.overlay_scroll = 0;
            self.overlay_follow_focus = true;
            self.needs_draw = true;
            return;
        }
        if close || button.close {
            self.overlay = None;
            self.overlay_scroll = 0;
        }
        self.execute_dialog_action(action, origin_tab);
        self.needs_draw = true;
    }

    pub fn execute_dialog_action(&mut self, action: ActionSpec, origin_tab: Option<String>) {
        let origin = origin_tab
            .as_deref()
            .and_then(|tid| self.tabs.iter().position(|t| t.id == tid))
            .unwrap_or(self.active);
        match self.prepare_action(origin, action) {
            Ok(PreparedAction::Done(_)) => {}
            Ok(PreparedAction::Deferred(cmd)) => self.pending_commands.push(cmd),
            Err(err) => self.toast(err.to_string(), Tone::Danger),
        }
    }

    pub fn open_plugins(&mut self) {
        self.refresh_plugins();
        self.overlay = Some(Overlay::Plugins { selected: 0 });
    }

    pub fn refresh_plugins(&mut self) {
        for p in &mut self.plugins {
            if !p.installing {
                p.installed = p.check_installed();
            }
        }
    }

    pub fn install_plugin(&mut self, index: usize) {
        let Some((installing, empty_cmd, name)) = self.plugins.get(index).map(|e| {
            (
                e.installing,
                e.install_cmd.trim().is_empty(),
                e.name.clone(),
            )
        }) else {
            return;
        };
        if installing {
            self.toast(format!("{name} is already installing…"), Tone::Info);
            return;
        }
        if empty_cmd {
            self.toast(
                format!("{name} requires manual installation via its provider installer"),
                Tone::Warning,
            );
            return;
        }
        let entry = &mut self.plugins[index];
        entry.installing = true;
        entry.status_note = Some("running installer…".to_string());
        let id = entry.id.clone();
        let cmd = entry.install_cmd.clone();
        let shell = self.cfg.shell();
        let tx = self.signal_tx.clone();
        spawn_plugin_install(id, cmd, shell, tx);
        self.toast(format!("Installing {name}…"), Tone::Info);
    }

    /// Copy `text` to the OS clipboard (and host terminal via OSC 52) and show a toast.
    pub fn copy_text_to_clipboard(&mut self, text: &str) {
        let trimmed = text.trim_end_matches('\n');
        if trimmed.is_empty() {
            return;
        }
        self.remember_copied(trimmed);
        #[cfg(not(test))]
        let native_ok = {
            let ok = crate::clipboard::copy_to_system_clipboard(trimmed);
            crate::clipboard::write_osc52_to_host_terminal(trimmed);
            ok
        };
        #[cfg(test)]
        let native_ok = true;
        let chars = trimmed.chars().count();
        if native_ok {
            self.toast(format!("Copied {chars} chars to clipboard"), Tone::Success);
        } else {
            // Not every terminal takes it, and none says so.
            let text = if cfg!(target_os = "linux") && std::env::var_os("SSH_TTY").is_none() {
                "Not copied unless your terminal helps: install xsel or wl-clipboard".to_string()
            } else {
                format!("Sent {chars} chars to your terminal to copy (OSC 52)")
            };
            self.toast(text, Tone::Warning);
        }
    }

    /// Text of the selection, including rows that were scrolled out of view.
    pub fn extract_selection_text(&self, sel: TextSelection) -> String {
        if !sel.is_non_empty() || self.selected_rows.is_empty() {
            return String::new();
        }
        let ((sc, sr), (ec, er)) = sel.normalized();
        let mut out_lines: Vec<&str> = Vec::new();
        for row in sr..=er {
            let line = self.selected_rows.get(&row).map_or("", String::as_str);
            let from = if row == sr { sc as usize } else { 0 };
            let to = if row == er { ec as usize } else { usize::MAX };
            out_lines.push(konsol_ui::text::slice_columns(line, from, to).trim_end());
        }
        while out_lines.last().is_some_and(|l| l.is_empty()) {
            out_lines.pop();
        }
        out_lines.join("\n")
    }

    /// Identifies what the center pane shows; a selection is only valid there.
    fn center_view_key(&self) -> String {
        let width = self.hits.center_inner.map_or(0, |r| r.width);
        let view = if let Some(id) = &self.active_orchestration {
            format!("orch:{id}:{:?}", self.orch_tab.get(id))
        } else if let Some(id) = &self.active_project {
            format!("project:{id}")
        } else if self.editor_in_front() {
            "editor".to_string()
        } else {
            let tab = self.tabs.get(self.active);
            format!("tab:{}", tab.map_or("", |t| t.id.as_str()))
        };
        format!("{view}:{width}")
    }

    pub(crate) fn clear_selection(&mut self) {
        self.selection = None;
        self.selecting_mouse = false;
        self.drag_pos = None;
        self.selected_rows.clear();
    }

    /// Map a screen position, clamped to the pane, to a selection position.
    fn selection_pos(&self, col: u16, row: u16, fixed: bool) -> Option<(u16, usize)> {
        let inner = self.hits.center_inner?;
        let (rect, top) = match self.hits.center_scroll {
            Some(area) if !fixed => (area.rect, area.top),
            _ => (inner, 0),
        };
        let x = col.clamp(inner.x, inner.right().saturating_sub(1)) - inner.x;
        let y = row.clamp(rect.y, rect.bottom().saturating_sub(1).max(rect.y)) - rect.y;
        Some((x, top + y as usize))
    }

    fn begin_selection(&mut self, col: u16, row: u16) {
        self.clear_selection();
        let fixed = self
            .hits
            .center_scroll
            .is_none_or(|area| !area.rect.contains(Position::new(col, row)));
        let Some(pos) = self.selection_pos(col, row, fixed) else {
            return;
        };
        self.selection = Some(TextSelection {
            start: pos,
            end: pos,
            fixed,
        });
        self.selecting_mouse = true;
        self.drag_pos = Some((col, row));
        self.selection_view = self.center_view_key();
        self.selection_follows_bottom = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| tab.scrollback == 0);
        self.capture_selected_rows();
    }

    /// Remember the visible rows, so text that scrolls away can still be copied.
    fn capture_selected_rows(&mut self) {
        let Some(sel) = self.selection else { return };
        let (top, height) = match self.hits.center_scroll {
            Some(area) if !sel.fixed => (area.top, area.rect.height as usize),
            _ => (0, self.hits.center_lines.len()),
        };
        for (i, line) in self.hits.center_lines.iter().take(height).enumerate() {
            self.selected_rows.insert(top + i, line.clone());
        }
    }

    /// Move the end of the selection to the text currently under the mouse.
    fn update_selection_end(&mut self) -> bool {
        if !self.selecting_mouse {
            return false;
        }
        let (Some(sel), Some((col, row))) = (self.selection, self.drag_pos) else {
            return false;
        };
        let Some(end) = self.selection_pos(col, row, sel.fixed) else {
            return false;
        };
        self.selection = Some(TextSelection { end, ..sel });
        end != sel.end
    }

    fn finish_selection(&mut self) {
        self.selecting_mouse = false;
        self.drag_pos = None;
        if let Some(sel) = self.selection.filter(|s| s.is_non_empty()) {
            let text = self.extract_selection_text(sel);
            if !text.is_empty() {
                self.copy_text_to_clipboard(&text);
            }
        } else {
            self.clear_selection();
        }
        // The transcript was held still for selecting; follow new output again.
        if self.selection_follows_bottom
            && let Some(tab) = self.tabs.get_mut(self.active)
            && tab.terminal.is_acp()
        {
            tab.scrollback = 0;
        }
    }

    /// Rows to scroll per step while a selection is dragged past the top
    /// (negative) or bottom edge of the pane; faster further away.
    pub fn autoscroll_step(&self) -> i32 {
        if self.wheel_turning() && self.hits.scroll_arrows.is_some() {
            return 1;
        }
        if self.bar_drag.is_some() {
            return self.held_grip();
        }
        if self.editor_in_front() && self.overlay.is_none() {
            return self.editor_autoscroll();
        }
        if !self.selecting_mouse || self.overlay.is_some() {
            return 0;
        }
        let (Some(sel), Some((_, row)), Some(area)) =
            (self.selection, self.drag_pos, self.hits.center_scroll)
        else {
            return 0;
        };
        if sel.fixed {
            return 0;
        }
        let speed = |distance: u16| i32::from(distance.div_ceil(2).clamp(1, 5));
        if row < area.rect.y && area.top > 0 {
            -speed(area.rect.y - row)
        } else if row >= area.rect.bottom() && area.top < area.max_top {
            speed(row - area.rect.bottom() + 1)
        } else {
            0
        }
    }

    pub fn autoscroll_selection(&mut self) {
        let step = self.autoscroll_step();
        if self.wheel_turning() || self.bar_drag.is_some() {
            return self.make_turns(self.held_grip());
        }
        if self.editor_in_front() {
            return self.editor_scroll(step);
        }
        if step != 0 && self.scroll_center(step) {
            self.selection_follows_bottom = false;
            self.update_selection_end();
            self.needs_draw = true;
        }
    }

    /// Scroll the center pane by `rows` (negative = up) within its content.
    pub(crate) fn scroll_center(&mut self, rows: i32) -> bool {
        let Some(area) = self.hits.center_scroll else {
            return false;
        };
        let top = area
            .top
            .saturating_add_signed(rows as isize)
            .min(area.max_top);
        if top == area.top {
            return false;
        }
        let from_bottom = area.max_top - top;
        if let Some(orch_id) = self.active_orchestration.clone() {
            let comms = self.orch_tab.get(&orch_id) == Some(&OrchestrationTab::Comms);
            self.orch_scroll
                .insert(orch_id, if comms { from_bottom } else { top });
        } else if let Some(pid) = self.active_project.clone() {
            self.project_scroll.insert(pid, top);
        } else if let Some(tab) = self.tabs.get_mut(self.active) {
            if let Some(handle) = &tab.terminal.handle {
                // Relative: output may have arrived since the last frame.
                let offset = handle
                    .scrollback()
                    .saturating_add_signed(area.top as isize - top as isize);
                handle.set_scrollback(offset);
                tab.scrollback = handle.scrollback();
            } else {
                tab.scrollback = from_bottom;
                // Rows added since the last frame must not shift the view.
                if let Some(view) = self.acp_view.as_mut() {
                    view.2 = top;
                    view.3 = from_bottom;
                }
            }
        }
        if let Some(area) = self.hits.center_scroll.as_mut() {
            area.top = top;
        }
        true
    }

    /// Copy the active drag selection if any, or the entire visible center pane.
    pub fn copy_selection_or_visible(&mut self) {
        if self.editor_in_front() {
            return self.editor_copy(false);
        }
        if let Some(sel) = self.selection.take().filter(|s| s.is_non_empty()) {
            let text = self.extract_selection_text(sel);
            if !text.is_empty() {
                self.copy_text_to_clipboard(&text);
                return;
            }
        }
        let mut lines: Vec<String> = self
            .hits
            .center_lines
            .iter()
            .map(|l| l.trim_end().to_string())
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        let joined = lines.join("\n");
        if joined.trim().is_empty() {
            self.toast("Nothing to copy in center pane", Tone::Muted);
        } else {
            self.copy_text_to_clipboard(&joined);
        }
    }

    pub async fn drain_pending(&mut self) {
        loop {
            let commands = std::mem::take(&mut self.pending_commands);
            let queued = std::mem::take(&mut self.ready_queued_tasks);
            let merges = std::mem::take(&mut self.finished_merges);
            if commands.is_empty() && queued.is_empty() && merges.is_empty() {
                break;
            }
            for (id, result) in merges {
                self.finish_pending_merge(id, result).await;
            }
            for cmd in commands {
                if let Err(err) = self.execute_command(cmd).await {
                    self.toast(err.to_string(), Tone::Danger);
                }
            }
            for task_id in queued {
                if let Err(err) = self.start_queued_task(&task_id).await {
                    self.toast(err.to_string(), Tone::Danger);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Keyboard / mouse handling
    // ------------------------------------------------------------------

    pub fn handle_event(&mut self, event: Event) {
        if matches!(event, Event::Key(_) | Event::Paste(_)) {
            self.updates.typed();
        }
        match event {
            Event::Key(key) if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) => {
                self.handle_key(key);
            }
            Event::Mouse(mouse) => self.handle_mouse(mouse),
            Event::Paste(text) => self.handle_paste(&text),
            Event::Resize(_, _) => {
                self.needs_draw = true;
            }
            _ => {}
        }
    }

    pub fn request_quit(&mut self) {
        self.prefix = false;
        // Only the first Konsol saves its tabs.
        let saves = self.cfg.persist_state
            && self.cfg.features.restore_tabs
            && self.store.as_ref().is_some_and(|s| s.own_session());
        self.overlay = Some(Overlay::ConfirmQuit {
            selected: 0,
            reopen: saves.then_some(true),
        });
    }

    fn quit(&mut self, reopen: Option<bool>) {
        self.overlay = None;
        self.forget_tabs = reopen == Some(false);
        self.should_quit = true;
    }

    /// Terminate every running child process (PTY process groups and ACP
    /// adapters) cleanly before exiting Konsol.
    pub async fn shutdown_all(&mut self) {
        for (_, (_, reply)) in self.permission_waiters.drain() {
            let _ = reply.send(AcpPermissionOutcome::Cancelled);
        }
        let tabs = std::mem::take(&mut self.tabs);
        if !self.antigravity_tabs.is_empty() {
            self.antigravity_tabs.clear();
            self.sync_antigravity_mcp_config();
        }
        for tab in tabs {
            let handle = tab.terminal.handle.as_ref();
            agent_link::remove_link_dir(&tab.id, handle.and_then(|h| h.kept_name()));
            if let Some(run) = &tab.run {
                run.clean_up();
            }
            if let Some(handle) = tab.terminal.handle {
                handle.kill();
                drop(handle);
            }
            if let Some(acp) = tab.terminal.acp {
                acp.shutdown().await;
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) {
        // Ctrl+Esc or Ctrl+Q opens the Quit confirmation dialog from anywhere.
        let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let is_quit_shortcut = is_ctrl
            && matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q')
            );
        if is_quit_shortcut {
            if !matches!(self.overlay, Some(Overlay::ConfirmQuit { .. })) {
                self.request_quit();
            }
            return;
        }
        // Cmd+Shift+P (SUPER+SHIFT+P) or Ctrl+Shift+P opens Settings from anywhere.
        let is_super = key.modifiers.contains(KeyModifiers::SUPER);
        if (is_super || is_ctrl)
            && key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P'))
        {
            self.open_settings();
            return;
        }
        // Ctrl+Shift+C copies the active drag selection (or visible center pane) to clipboard.
        if is_ctrl
            && key.modifiers.contains(KeyModifiers::SHIFT)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.copy_selection_or_visible();
            return;
        }
        // Ctrl+V / Cmd+V pastes the system clipboard into Konsol-owned input
        // fields/dialogs. When a raw PTY terminal is focused we keep forwarding
        // the key to the PTY and rely on the host terminal's paste shortcut.
        if (is_ctrl || is_super)
            && matches!(key.code, KeyCode::Char('v') | KeyCode::Char('V'))
            && self.embedded_input_has_focus()
        {
            if self.overlay.is_none() && self.editor_in_front() {
                self.prefix = false;
                self.editor_paste_clipboard();
                return;
            }
            if let Some(text) = crate::clipboard::read_from_system_clipboard()
                && !text.is_empty()
            {
                self.handle_paste(&text);
            } else {
                self.paste_picture(None);
            }
            return;
        }
        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }
        if key.code == KeyCode::Esc && self.toolbar_edit_mode {
            let center_terminal_alive = self.focus == Focus::Center
                && self.tab_in_front()
                && self
                    .tabs
                    .get(self.active)
                    .is_some_and(|t| t.terminal.is_alive());
            let comms_composing = self.active_orchestration.as_deref().is_some_and(|id| {
                self.orch_tab.get(id).copied() == Some(OrchestrationTab::Comms)
                    && self.orch_comms_composing.get(id).copied().unwrap_or(false)
            });
            // Edit mode is non-modal: never steal Esc from a live terminal or
            // Comms composer; those users can click outside or the ✎ icon.
            if !center_terminal_alive && !comms_composing {
                self.toolbar_edit_mode = false;
                self.toolbar_drag = None;
                self.needs_draw = true;
                self.toast("Action bar edit mode off", Tone::Muted);
                return;
            }
        }
        if self.prefix {
            self.prefix = false;
            self.handle_prefix_key(key);
            return;
        }
        if key.code == KeyCode::Char('b') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.prefix = true;
            return;
        }
        if self.find_key(key) {
            return;
        }
        match self.focus {
            Focus::Center => self.forward_key_to_terminal(key),
            Focus::Left => self.handle_panel_key(Side::Left, key),
            Focus::Right => self.handle_panel_key(Side::Right, key),
        }
    }

    pub(crate) fn embedded_input_has_focus(&self) -> bool {
        if self.overlay.is_some() {
            return true;
        }
        if self.focus != Focus::Center {
            return false;
        }
        if let Some(orch_id) = &self.active_orchestration {
            return self.orch_tab.get(orch_id).copied() == Some(OrchestrationTab::Comms)
                && self
                    .orch_comms_composing
                    .get(orch_id)
                    .copied()
                    .unwrap_or(false);
        }
        if self.active_project.is_some() {
            return false;
        }
        if self.editor_in_front() {
            return true;
        }
        self.tabs
            .get(self.active)
            .is_some_and(|t| t.terminal.is_acp())
    }

    fn forward_key_to_terminal(&mut self, key: KeyEvent) {
        if self.active_orchestration.is_some() {
            self.handle_orchestration_key(key);
            return;
        }
        if self.active_project.is_some() {
            self.handle_project_key(key);
            return;
        }
        if self.editor_in_front() {
            self.editor_key(key);
            return;
        }
        let is_acp = self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.terminal.is_acp());
        if is_acp {
            self.handle_acp_key(key);
            return;
        }
        if !self.paste_key(key) {
            self.send_key(key);
        }
    }

    /// Give a key to the program of the active tab.
    pub(crate) fn send_key(&mut self, key: KeyEvent) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let Some(handle) = tab.terminal.handle.clone() else {
            return;
        };
        if tab.scrollback > 0 {
            tab.scrollback = 0;
            handle.set_scrollback(0);
        }
        if key.code == KeyCode::Enter {
            // Agents show the end when something is sent.
            tab.terminal.wheel = Default::default();
            self.turns = Default::default();
        }
        let app_cursor = handle.with_screen(|s| s.application_cursor());
        let bytes = encode::encode_key_with_mode(&key, app_cursor);
        if !bytes.is_empty() {
            let _ = handle.write(&bytes);
        }
    }

    fn handle_acp_key(&mut self, key: KeyEvent) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(acp) = &tab.terminal.acp {
                    acp.cancel();
                }
                self.toast("Sent ACP session/cancel", Tone::Warning);
            }
            KeyCode::Enter => {
                let text = std::mem::take(&mut tab.terminal.acp_input);
                tab.terminal.acp_input_cursor = 0;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return;
                }
                let active = self.active;
                if let Err(err) = self.write_terminal(active, trimmed, true) {
                    self.toast(err.to_string(), Tone::Danger);
                } else {
                    self.mark_task_active_for_tab(active);
                }
            }
            KeyCode::Backspace => {
                text_input::backspace(
                    &mut tab.terminal.acp_input,
                    &mut tab.terminal.acp_input_cursor,
                );
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
                text_input::apply_nav(
                    key.code,
                    &mut tab.terminal.acp_input,
                    &mut tab.terminal.acp_input_cursor,
                );
            }
            KeyCode::PageUp => {
                tab.scrollback = tab.scrollback.saturating_add(10);
            }
            KeyCode::PageDown => {
                tab.scrollback = tab.scrollback.saturating_sub(10);
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                text_input::insert_char(
                    &mut tab.terminal.acp_input,
                    &mut tab.terminal.acp_input_cursor,
                    c,
                    1_000_000,
                );
            }
            _ => {}
        }
    }

    fn handle_paste(&mut self, text: &str) {
        // Pasted text must not act as keys or end the paste early.
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            .collect();
        let text = text.as_str();
        if self.prefix {
            return;
        }
        if text.is_empty() {
            // How some terminals paste a picture.
            return self.paste_picture(None);
        }
        if let Some(files) = crate::drops::dropped(text)
            && self.enter_files(&files, text.ends_with(' '))
        {
            return;
        }
        self.paste_text(text);
    }

    pub(crate) fn paste_text(&mut self, text: &str) {
        let clean_single_line = |raw: &str| -> String {
            raw.chars()
                .map(|c| {
                    if c == '\n' || c == '\r' || c == '\t' {
                        ' '
                    } else {
                        c
                    }
                })
                .filter(|c| !c.is_control())
                .collect()
        };
        if self.palette_paste(&clean_single_line(text)) || self.color_paste(text) {
            return;
        }
        if self.overlay.is_none() && self.find_paste(&clean_single_line(text)) {
            return;
        }
        if self.overlay.is_none() && self.focus == Focus::Center && self.editor_in_front() {
            self.editor_paste(text);
            return;
        }
        let custom_field_count = match &self.overlay {
            Some(Overlay::CustomDialog { dialog_id, .. }) => self
                .custom_dialogs
                .get(dialog_id)
                .map(|d| d.fields.len())
                .unwrap_or(0),
            _ => 0,
        };
        match self.overlay.as_mut() {
            Some(Overlay::NewThread(state)) => {
                let cleaned = clean_single_line(text);
                match state.step {
                    NewThreadStep::Name => {
                        text_input::insert_str(
                            &mut state.name,
                            &mut state.name_cursor,
                            &cleaned,
                            80,
                        );
                    }
                    NewThreadStep::Prompt => {
                        text_input::insert_str(
                            &mut state.prompt,
                            &mut state.prompt_cursor,
                            &cleaned,
                            4000,
                        );
                    }
                    NewThreadStep::Agent => {}
                }
                return;
            }
            Some(Overlay::NewOrchestration {
                step,
                name,
                name_cursor,
                goal,
                goal_cursor,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                if *step == 0 {
                    text_input::insert_str(name, name_cursor, &cleaned, 80);
                } else {
                    text_input::insert_str(goal, goal_cursor, &cleaned, 2000);
                }
                *error = None;
                return;
            }
            Some(Overlay::OrchRolePicker {
                custom_mode: true,
                custom_field,
                custom_title,
                custom_title_cursor,
                custom_instructions,
                custom_instructions_cursor,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                if *custom_field == 0 {
                    text_input::insert_str(custom_title, custom_title_cursor, &cleaned, 60);
                } else {
                    text_input::insert_str(
                        custom_instructions,
                        custom_instructions_cursor,
                        &cleaned,
                        4000,
                    );
                }
                *error = None;
                return;
            }
            Some(Overlay::OrchModelPicker {
                custom_mode: true,
                custom_value,
                custom_value_cursor,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(custom_value, custom_value_cursor, &cleaned, 120);
                return;
            }
            Some(Overlay::OrchModelPicker {
                custom_mode: false,
                filter,
                filter_cursor,
                selected,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(filter, filter_cursor, &cleaned, 80);
                *selected = 0;
                return;
            }
            Some(Overlay::OrchEditGoal { value, cursor, .. }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(value, cursor, &cleaned, 2000);
                return;
            }
            Some(Overlay::OrchAddGoal { value, cursor, .. }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(value, cursor, &cleaned, 500);
                return;
            }
            Some(Overlay::Rename { value, cursor, .. }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(value, cursor, &cleaned, 80);
                return;
            }
            Some(Overlay::ConfirmDeleteOrchestration {
                confirm_input,
                confirm_input_cursor,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(confirm_input, confirm_input_cursor, &cleaned, 32);
                *error = None;
                return;
            }
            Some(Overlay::Settings {
                mcp_port_input,
                mcp_port_cursor,
                editing_port,
                error,
                ..
            }) => {
                if *editing_port {
                    let cleaned: String = clean_single_line(text)
                        .chars()
                        .filter(|c| c.is_ascii_digit())
                        .collect();
                    text_input::insert_str(mcp_port_input, mcp_port_cursor, &cleaned, 5);
                    *error = None;
                }
                return;
            }
            Some(Overlay::FolderPicker {
                creating_folder: true,
                new_folder_name,
                new_folder_name_cursor,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(new_folder_name, new_folder_name_cursor, &cleaned, 80);
                *error = None;
                return;
            }
            Some(Overlay::FolderPicker {
                creating_folder: false,
                current_dir,
                path_input,
                path_cursor,
                editing_path,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                if cleaned.is_empty() {
                    return;
                }
                let current_text = current_dir.to_string_lossy();
                let replace_all = !*editing_path
                    || *path_input == current_text
                    || path_input.as_str() == "/"
                    || path_input.as_str() == "~";
                if replace_all {
                    path_input.clear();
                    path_input.push_str(&cleaned);
                } else {
                    text_input::insert_str(path_input, path_cursor, &cleaned, 1024);
                }
                *path_cursor = path_input.chars().count();
                *editing_path = true;
                *error = None;
                return;
            }
            Some(Overlay::ProjectsList {
                filter,
                filter_cursor,
                selected,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                text_input::insert_str(filter, filter_cursor, &cleaned, 60);
                *selected = 0;
                return;
            }
            Some(Overlay::ToolbarEditor {
                label,
                label_cursor,
                icon_input,
                icon_input_cursor,
                command,
                command_cursor,
                active_field,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                match *active_field {
                    1 => text_input::insert_str(label, label_cursor, &cleaned, 32),
                    2 => text_input::insert_str(icon_input, icon_input_cursor, &cleaned, 42),
                    3 => text_input::insert_str(command, command_cursor, &cleaned, 240),
                    _ => {}
                }
                *error = None;
                return;
            }
            Some(Overlay::CustomDialog {
                values,
                cursors,
                active_field,
                error,
                ..
            }) => {
                if *active_field < custom_field_count
                    && let (Some(v), Some(c)) = (
                        values.get_mut(*active_field),
                        cursors.get_mut(*active_field),
                    )
                {
                    let cleaned = clean_single_line(text);
                    text_input::insert_str(v, c, &cleaned, 500);
                    *error = None;
                }
                return;
            }
            Some(Overlay::RemoteEditor {
                name,
                name_cursor,
                host,
                host_cursor,
                user,
                user_cursor,
                port,
                port_cursor,
                identity_file,
                identity_file_cursor,
                active_field,
                error,
                ..
            }) => {
                let cleaned = clean_single_line(text);
                match *active_field {
                    1 => text_input::insert_str(name, name_cursor, &cleaned, 60),
                    2 => text_input::insert_str(host, host_cursor, &cleaned, 120),
                    3 => text_input::insert_str(user, user_cursor, &cleaned, 60),
                    4 => {
                        let digits: String =
                            cleaned.chars().filter(|c| c.is_ascii_digit()).collect();
                        text_input::insert_str(port, port_cursor, &digits, 5);
                    }
                    5 => text_input::insert_str(identity_file, identity_file_cursor, &cleaned, 240),
                    _ => {}
                }
                *error = None;
                return;
            }
            Some(_) => return,
            None => {}
        }
        if self.focus == Focus::Center
            && let Some(orch_id) = self.active_orchestration.clone()
        {
            if self.orch_tab.get(&orch_id).copied() == Some(OrchestrationTab::Comms)
                && self
                    .orch_comms_composing
                    .get(&orch_id)
                    .copied()
                    .unwrap_or(false)
            {
                let cleaned = clean_single_line(text);
                let cursor = self.orch_comms_cursor.entry(orch_id.clone()).or_insert(0);
                let buf = self.orch_comms_input.entry(orch_id).or_default();
                text_input::insert_str(buf, cursor, &cleaned, 4000);
            }
            return;
        }
        if self.focus != Focus::Center {
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        if tab.terminal.is_acp() {
            text_input::insert_str(
                &mut tab.terminal.acp_input,
                &mut tab.terminal.acp_input_cursor,
                text,
                1_000_000,
            );
            return;
        }
        let Some(handle) = tab.terminal.handle.clone() else {
            return;
        };
        if tab.scrollback > 0 {
            tab.scrollback = 0;
            handle.set_scrollback(0);
        }
        let _ = handle.paste(text);
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) {
        if self.palette_key(key) || self.color_key(key) || self.update_key(key) {
            return;
        }
        let Some(mut overlay) = self.overlay.take() else {
            return;
        };
        let mut action: Option<OverlayAction> = None;
        let mut keep_open = true;

        match &mut overlay {
            Overlay::Help | Overlay::McpInfo | Overlay::ToolbarInfo => match key.code {
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Char('q')
                | KeyCode::Char('?')
                | KeyCode::Char('m') => {
                    keep_open = false;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(1);
                }
                KeyCode::PageUp => {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(8);
                }
                KeyCode::PageDown => {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(8);
                }
                _ => {}
            },
            Overlay::Usage => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(1);
                }
                KeyCode::PageUp => {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(8);
                }
                KeyCode::PageDown => {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(8);
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    action = Some(OverlayAction::RefreshUsage);
                }
                _ => {}
            },
            Overlay::AgentPicker { selected, len } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < *len {
                        *selected += 1;
                    }
                }
                KeyCode::Enter => action = Some(OverlayAction::Spawn(*selected)),
                _ => {}
            },
            Overlay::Rename {
                target,
                value,
                cursor,
            } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Enter => {
                    action = Some(OverlayAction::Rename {
                        target: target.clone(),
                        value: value.trim().to_string(),
                    });
                }
                KeyCode::Backspace => text_input::backspace(value, cursor),
                KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End | KeyCode::Delete => {
                    text_input::apply_nav(key.code, value, cursor);
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    text_input::insert_char(value, cursor, c, 80);
                }
                _ => {}
            },
            // Handled by `palette_key`, `color_key` and `update_key`.
            Overlay::Palette(_) | Overlay::Form(_) | Overlay::Color(_) | Overlay::Update { .. } => {
            }
            Overlay::ConfirmQuit { selected, reopen } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => keep_open = false,
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    action = Some(OverlayAction::ConfirmQuit { reopen: *reopen })
                }
                KeyCode::Char(' ') => {
                    if let Some(reopen) = reopen {
                        *reopen = !*reopen;
                    }
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Char('h')
                | KeyCode::Char('l') => {
                    *selected = if *selected == 0 { 1 } else { 0 };
                }
                KeyCode::Enter => {
                    if *selected == 0 {
                        action = Some(OverlayAction::ConfirmQuit { reopen: *reopen });
                    } else {
                        keep_open = false;
                    }
                }
                _ => {}
            },
            Overlay::NewThread(state) => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match state.step {
                    NewThreadStep::Name => match key.code {
                        KeyCode::Esc => keep_open = false,
                        KeyCode::Enter => {
                            let name = state.name.trim().to_string();
                            if name.is_empty() {
                                state.error =
                                    Some("Please enter a name for the thread".to_string());
                            } else {
                                state.error = None;
                                state.step = NewThreadStep::Agent;
                            }
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(&mut state.name, &mut state.name_cursor);
                            state.error = None;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(
                                key.code,
                                &mut state.name,
                                &mut state.name_cursor,
                            );
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(&mut state.name, &mut state.name_cursor, c, 80);
                            state.error = None;
                        }
                        _ => {}
                    },
                    NewThreadStep::Agent => match key.code {
                        KeyCode::Esc => {
                            state.step = NewThreadStep::Name;
                            state.error = None;
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            state.agent_idx = state.agent_idx.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if state.agent_idx + 1 < state.agents.len() {
                                state.agent_idx += 1;
                            }
                        }
                        KeyCode::Enter => {
                            state.step = NewThreadStep::Prompt;
                            let workspace = self.active_workspace();
                            state.worktree_enabled = self.in_git_repo(&workspace);
                            state.worktree = state.worktree_enabled;
                            state.error = None;
                        }
                        _ => {}
                    },
                    NewThreadStep::Prompt => match key.code {
                        KeyCode::Esc => {
                            state.step = NewThreadStep::Agent;
                            state.error = None;
                        }
                        KeyCode::Tab => {
                            if state.worktree_enabled {
                                state.worktree = !state.worktree;
                            }
                        }
                        KeyCode::Enter => {
                            let name = state.name.trim().to_string();
                            let agent = state
                                .agents
                                .get(state.agent_idx)
                                .cloned()
                                .unwrap_or_else(|| "shell".to_string());
                            action = Some(OverlayAction::StartThread {
                                name,
                                agent,
                                prompt: state.prompt.clone(),
                                worktree: state.worktree && state.worktree_enabled,
                            });
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(&mut state.prompt, &mut state.prompt_cursor);
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(
                                key.code,
                                &mut state.prompt,
                                &mut state.prompt_cursor,
                            );
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(
                                &mut state.prompt,
                                &mut state.prompt_cursor,
                                c,
                                4000,
                            );
                        }
                        _ => {}
                    },
                }
            }
            Overlay::NewOrchestration {
                step,
                name,
                name_cursor,
                goal,
                goal_cursor,
                error,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if *step == 0 {
                    match key.code {
                        KeyCode::Esc => keep_open = false,
                        KeyCode::Enter => {
                            if name.trim().is_empty() {
                                *error = Some("Please enter an orchestration name".to_string());
                            } else {
                                *error = None;
                                *step = 1;
                                *goal_cursor = goal.chars().count();
                            }
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(name, name_cursor);
                            *error = None;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(key.code, name, name_cursor);
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(name, name_cursor, c, 80);
                            *error = None;
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Esc => {
                            *step = 0;
                            *error = None;
                            *name_cursor = name.chars().count();
                        }
                        KeyCode::Enter => {
                            action = Some(OverlayAction::CreateOrchestration {
                                name: name.trim().to_string(),
                                goal: goal.trim().to_string(),
                            });
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(goal, goal_cursor);
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(key.code, goal, goal_cursor);
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(goal, goal_cursor, c, 2000);
                        }
                        _ => {}
                    }
                }
            }
            Overlay::OrchAddAgent {
                orch_id,
                selected,
                agents,
            } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < agents.len() {
                        *selected += 1;
                    }
                }
                KeyCode::Enter => {
                    if let Some(agent) = agents.get(*selected).cloned() {
                        action = Some(OverlayAction::AddOrchAgent {
                            orch_id: orch_id.clone(),
                            agent,
                        });
                    }
                }
                _ => {}
            },
            Overlay::OrchRolePicker {
                orch_id,
                agent_id,
                selected,
                custom_mode,
                custom_field,
                custom_title,
                custom_title_cursor,
                custom_instructions,
                custom_instructions_cursor,
                error,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                let presets = AgentAssignment::built_in_presets();
                if *custom_mode {
                    match key.code {
                        KeyCode::Esc => {
                            *custom_mode = false;
                            *error = None;
                        }
                        KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                            *custom_field = if *custom_field == 0 { 1 } else { 0 };
                            *error = None;
                        }
                        KeyCode::Enter => {
                            if *custom_field == 0 && custom_instructions.trim().is_empty() {
                                if custom_title.trim().is_empty() {
                                    *error = Some("Please enter a custom role title".to_string());
                                } else {
                                    *custom_field = 1;
                                    *error = None;
                                }
                            } else {
                                let title = custom_title.trim().to_string();
                                let instructions = custom_instructions.trim().to_string();
                                if title.is_empty() {
                                    *error = Some("Please enter a custom role title".to_string());
                                    *custom_field = 0;
                                } else if instructions.is_empty() {
                                    *error = Some(
                                        "Please enter instructions / description for this agent"
                                            .to_string(),
                                    );
                                    *custom_field = 1;
                                } else {
                                    action = Some(OverlayAction::SetOrchRole {
                                        orch_id: orch_id.clone(),
                                        agent_id: agent_id.clone(),
                                        assignment: AgentAssignment::Custom {
                                            title,
                                            instructions,
                                        },
                                    });
                                }
                            }
                        }
                        KeyCode::Backspace => {
                            if *custom_field == 0 {
                                text_input::backspace(custom_title, custom_title_cursor);
                            } else {
                                text_input::backspace(
                                    custom_instructions,
                                    custom_instructions_cursor,
                                );
                            }
                            *error = None;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            if *custom_field == 0 {
                                text_input::apply_nav(key.code, custom_title, custom_title_cursor);
                            } else {
                                text_input::apply_nav(
                                    key.code,
                                    custom_instructions,
                                    custom_instructions_cursor,
                                );
                            }
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            if *custom_field == 0 {
                                text_input::insert_char(custom_title, custom_title_cursor, c, 60);
                            } else {
                                text_input::insert_char(
                                    custom_instructions,
                                    custom_instructions_cursor,
                                    c,
                                    4000,
                                );
                            }
                            *error = None;
                        }
                        _ => {}
                    }
                } else {
                    let max_idx = presets.len(); // last item is "+ Custom..."
                    match key.code {
                        KeyCode::Esc => keep_open = false,
                        KeyCode::Up | KeyCode::Char('k') => {
                            *selected = selected.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if *selected < max_idx {
                                *selected += 1;
                            }
                        }
                        KeyCode::Enter => {
                            if *selected < presets.len() {
                                action = Some(OverlayAction::SetOrchRole {
                                    orch_id: orch_id.clone(),
                                    agent_id: agent_id.clone(),
                                    assignment: presets[*selected].clone(),
                                });
                            } else {
                                *custom_mode = true;
                                *custom_field = 0;
                                *custom_title_cursor = custom_title.chars().count();
                                *custom_instructions_cursor = custom_instructions.chars().count();
                                *error = None;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Overlay::OrchModelPicker {
                orch_id,
                agent_id,
                agent_name,
                selected,
                models,
                filter,
                filter_cursor,
                loading,
                custom_mode,
                custom_value,
                custom_value_cursor,
                ..
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if *custom_mode {
                    match key.code {
                        KeyCode::Esc => {
                            *custom_mode = false;
                            *filter_cursor = filter.chars().count();
                        }
                        KeyCode::Enter => {
                            let val = custom_value.trim().to_string();
                            action = Some(OverlayAction::SetOrchModel {
                                orch_id: orch_id.clone(),
                                agent_id: agent_id.clone(),
                                model: if val.is_empty() { None } else { Some(val) },
                            });
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(custom_value, custom_value_cursor);
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(key.code, custom_value, custom_value_cursor);
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(custom_value, custom_value_cursor, c, 120);
                        }
                        _ => {}
                    }
                } else {
                    let filtered = filter_model_list(models, filter);
                    let max_idx = filtered.len(); // last item is "+ Custom model..."
                    if *selected > max_idx {
                        *selected = max_idx;
                    }
                    match key.code {
                        KeyCode::Esc => {
                            if !filter.is_empty() {
                                filter.clear();
                                *filter_cursor = 0;
                                *selected = 0;
                            } else {
                                keep_open = false;
                            }
                        }
                        KeyCode::Char('r') if ctrl => {
                            *loading = true;
                            action = Some(OverlayAction::RefreshModels {
                                agent_name: agent_name.clone(),
                            });
                        }
                        KeyCode::Up => {
                            *selected = selected.saturating_sub(1);
                        }
                        KeyCode::Down => {
                            if *selected < max_idx {
                                *selected += 1;
                            }
                        }
                        KeyCode::PageUp => {
                            *selected = selected.saturating_sub(8);
                        }
                        KeyCode::PageDown => {
                            *selected = (*selected + 8).min(max_idx);
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(filter, filter_cursor);
                            *selected = 0;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(key.code, filter, filter_cursor);
                            if key.code == KeyCode::Delete {
                                *selected = 0;
                            }
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(filter, filter_cursor, c, 80);
                            *selected = 0;
                        }
                        KeyCode::Enter => {
                            if *selected < filtered.len() {
                                let picked = filtered[*selected].to_string();
                                action = Some(OverlayAction::SetOrchModel {
                                    orch_id: orch_id.clone(),
                                    agent_id: agent_id.clone(),
                                    model: if picked == "default" {
                                        None
                                    } else {
                                        Some(picked)
                                    },
                                });
                            } else {
                                *custom_mode = true;
                                *custom_value_cursor = custom_value.chars().count();
                            }
                        }
                        _ => {}
                    }
                }
            }
            Overlay::OrchEffortPicker {
                orch_id,
                agent_id,
                selected,
            } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < EffortLevel::ALL.len() {
                        *selected += 1;
                    }
                }
                KeyCode::Enter => {
                    let effort = EffortLevel::ALL
                        .get(*selected)
                        .copied()
                        .unwrap_or(EffortLevel::Default);
                    action = Some(OverlayAction::SetOrchEffort {
                        orch_id: orch_id.clone(),
                        agent_id: agent_id.clone(),
                        effort,
                    });
                }
                _ => {}
            },
            Overlay::OrchColorPicker {
                orch_id,
                agent_id,
                selected,
            } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    // The last row opens the color picker.
                    if *selected < AgentColor::ALL.len() {
                        *selected += 1;
                    }
                }
                KeyCode::Enter if *selected == AgentColor::ALL.len() => {
                    action = Some(OverlayAction::Color(ColorTarget::Agent {
                        orch: orch_id.clone(),
                        agent: agent_id.clone(),
                    }));
                }
                KeyCode::Enter => {
                    let color = AgentColor::ALL
                        .get(*selected)
                        .copied()
                        .unwrap_or(AgentColor::Auto);
                    action = Some(OverlayAction::SetOrchColor {
                        orch_id: orch_id.clone(),
                        agent_id: agent_id.clone(),
                        color,
                    });
                }
                _ => {}
            },
            Overlay::OrchEditGoal {
                orch_id,
                value,
                cursor,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => keep_open = false,
                    KeyCode::Enter => {
                        action = Some(OverlayAction::SaveOrchGoal {
                            orch_id: orch_id.clone(),
                            goal: value.trim().to_string(),
                        });
                    }
                    KeyCode::Backspace => {
                        text_input::backspace(value, cursor);
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete => {
                        text_input::apply_nav(key.code, value, cursor);
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        text_input::insert_char(value, cursor, c, 2000);
                    }
                    _ => {}
                }
            }
            Overlay::OrchAddGoal {
                orch_id,
                value,
                cursor,
                edit_index,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => keep_open = false,
                    KeyCode::Enter => {
                        let goal = value.trim().to_string();
                        if goal.is_empty() {
                            keep_open = true;
                        } else {
                            action = Some(OverlayAction::AddOrchGoal {
                                orch_id: orch_id.clone(),
                                goal,
                                edit_index: *edit_index,
                            });
                        }
                    }
                    KeyCode::Backspace => text_input::backspace(value, cursor),
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete => {
                        text_input::apply_nav(key.code, value, cursor);
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        text_input::insert_char(value, cursor, c, 500);
                    }
                    _ => {}
                }
            }
            Overlay::OrchNextGoal { orch_id, selected } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(2);
                }
                KeyCode::Enter => match *selected {
                    0 => {
                        action = Some(OverlayAction::StartNextOrchGoal {
                            orch_id: orch_id.clone(),
                            keep_lead: false,
                        })
                    }
                    1 => {
                        action = Some(OverlayAction::StartNextOrchGoal {
                            orch_id: orch_id.clone(),
                            keep_lead: true,
                        })
                    }
                    _ => keep_open = false,
                },
                _ => {}
            },
            Overlay::ConfirmDeleteOrchestration {
                target,
                confirm_input,
                confirm_input_cursor,
                error,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => keep_open = false,
                    KeyCode::Backspace => {
                        text_input::backspace(confirm_input, confirm_input_cursor);
                        *error = None;
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete => {
                        text_input::apply_nav(key.code, confirm_input, confirm_input_cursor);
                    }
                    KeyCode::Enter => {
                        if confirm_input.trim().eq_ignore_ascii_case("delete") {
                            action = Some(OverlayAction::DeleteEntry(target.clone()));
                        } else {
                            *error = Some("Type \"delete\" to confirm".to_string());
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        text_input::insert_char(confirm_input, confirm_input_cursor, c, 32);
                        *error = None;
                    }
                    _ => {}
                }
            }
            Overlay::ConfirmDeleteRemote {
                remote_id,
                selected,
                ..
            } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => keep_open = false,
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    action = Some(OverlayAction::DeleteRemote {
                        remote_id: remote_id.clone(),
                    });
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Char('h')
                | KeyCode::Char('l') => {
                    *selected = if *selected == 0 { 1 } else { 0 };
                }
                KeyCode::Enter => {
                    if *selected == 0 {
                        action = Some(OverlayAction::DeleteRemote {
                            remote_id: remote_id.clone(),
                        });
                    } else {
                        keep_open = false;
                    }
                }
                _ => {}
            },
            Overlay::ConfirmRemoveAgent {
                orch_id,
                agent_id,
                selected,
            } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => keep_open = false,
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    action = Some(OverlayAction::ConfirmRemoveAgent {
                        orch_id: orch_id.clone(),
                        agent_id: agent_id.clone(),
                    });
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Char('h')
                | KeyCode::Char('l') => {
                    *selected = if *selected == 0 { 1 } else { 0 };
                }
                KeyCode::Enter => {
                    if *selected == 0 {
                        action = Some(OverlayAction::ConfirmRemoveAgent {
                            orch_id: orch_id.clone(),
                            agent_id: agent_id.clone(),
                        });
                    } else {
                        keep_open = false;
                    }
                }
                _ => {}
            },
            Overlay::Plugins { selected } => {
                let len = self.plugins.len();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => keep_open = false,
                    KeyCode::Up | KeyCode::Char('k') => {
                        *selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if *selected + 1 < len {
                            *selected += 1;
                        }
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') => {
                        action = Some(OverlayAction::RefreshPlugins);
                    }
                    KeyCode::Enter => {
                        action = Some(OverlayAction::InstallPlugin(*selected));
                    }
                    _ => {}
                }
            }
            Overlay::Settings {
                selected,
                mcp_port_input,
                mcp_port_cursor,
                editing_port,
                error,
            } => {
                let pages = Feature::pages();
                let is = |row: Row| *selected == row as usize;
                if *editing_port {
                    match key.code {
                        KeyCode::Esc => {
                            *editing_port = false;
                            *mcp_port_input = self.cfg.mcp.port.to_string();
                            *error = None;
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(mcp_port_input, mcp_port_cursor);
                            *error = None;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(key.code, mcp_port_input, mcp_port_cursor);
                        }
                        KeyCode::Enter => match mcp_port_input.trim().parse::<u16>() {
                            Ok(port) if port > 0 => {
                                *editing_port = false;
                                *error = None;
                                action = Some(OverlayAction::ApplyMcpPort(port));
                            }
                            _ => {
                                *error = Some("Enter a valid port number (1-65535)".to_string());
                            }
                        },
                        KeyCode::Char(c) if c.is_ascii_digit() => {
                            text_input::insert_char(mcp_port_input, mcp_port_cursor, c, 5);
                            *error = None;
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => keep_open = false,
                        KeyCode::Up | KeyCode::Char('k') => {
                            *selected = settings::neighbor(*selected, -1, &pages);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            *selected = settings::neighbor(*selected, 1, &pages);
                        }
                        KeyCode::Left | KeyCode::BackTab | KeyCode::PageUp => {
                            *selected = settings::neighbor_page(*selected, -1, &pages);
                        }
                        KeyCode::Right | KeyCode::Tab | KeyCode::PageDown => {
                            *selected = settings::neighbor_page(*selected, 1, &pages);
                        }
                        KeyCode::Char(' ') | KeyCode::Enter => {
                            *error = None;
                            let feature = selected
                                .checked_sub(settings::SWITCHES)
                                .and_then(|i| Feature::ALL.get(i));
                            if let Some(preset) = ThemeAccentPreset::ALL.get(*selected) {
                                let name = preset.as_str().to_string();
                                action = Some(OverlayAction::ApplyAccent(name));
                            } else if let Some(feature) = feature {
                                action = Some(OverlayAction::ToggleFeature(*feature));
                            } else if is(Row::Accent) {
                                action = Some(OverlayAction::Color(ColorTarget::Accent));
                            } else if is(Row::Navigation) {
                                action = Some(OverlayAction::Color(ColorTarget::Navigation));
                            } else if is(Row::Background) {
                                action = Some(OverlayAction::Color(ColorTarget::Background));
                            } else if is(Row::ResetTheme) {
                                action = Some(OverlayAction::AskThemeReset);
                            } else if is(Row::AutoMode) {
                                action = Some(OverlayAction::ToggleAutoMode);
                            } else if is(Row::SystemStats) {
                                action = Some(OverlayAction::ToggleSystemStats);
                            } else if is(Row::UsageButton) {
                                action = Some(OverlayAction::ToggleUsageButton);
                            } else if is(Row::Server) {
                                action = Some(OverlayAction::ToggleMcpServer);
                            } else if is(Row::Port) {
                                *editing_port = true;
                                *mcp_port_cursor = mcp_port_input.chars().count();
                            } else if is(Row::Plugins) {
                                action = Some(OverlayAction::OpenPluginsFromSettings);
                            } else {
                                action = Some(OverlayAction::TerminalColors);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Overlay::FolderPicker {
                current_dir,
                entries,
                selected,
                show_hidden,
                creating_folder,
                new_folder_name,
                new_folder_name_cursor,
                path_input,
                path_cursor,
                editing_path,
                error,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if *editing_path {
                    match key.code {
                        KeyCode::Esc | KeyCode::Tab => {
                            *editing_path = false;
                            *error = None;
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(path_input, path_cursor);
                            *error = None;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(key.code, path_input, path_cursor);
                        }
                        KeyCode::Enter => {
                            let raw = path_input.trim();
                            if raw.is_empty() {
                                *error = Some("Enter a full folder path".to_string());
                            } else {
                                let expanded = expand_tilde(raw);
                                let candidate = if expanded.is_absolute() {
                                    expanded
                                } else {
                                    current_dir.join(expanded)
                                };
                                let resolved =
                                    std::fs::canonicalize(&candidate).unwrap_or(candidate);
                                if !resolved.exists() {
                                    *error = Some(format!(
                                        "Path not found: {}",
                                        display_path(&resolved)
                                    ));
                                } else if !resolved.is_dir() {
                                    *error =
                                        Some(format!("Not a folder: {}", display_path(&resolved)));
                                } else {
                                    match crate::projects::read_folder_entries_safe(
                                        &resolved,
                                        *show_hidden,
                                    ) {
                                        Ok(list) => {
                                            *selected =
                                                crate::projects::folder_start_row(&list, None);
                                            *current_dir = resolved;
                                            *entries = list;
                                            *editing_path = false;
                                            *path_input =
                                                current_dir.to_string_lossy().into_owned();
                                            *path_cursor = path_input.chars().count();
                                            *error = None;
                                        }
                                        Err(err) => *error = Some(err),
                                    }
                                }
                            }
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(path_input, path_cursor, c, 1024);
                            *error = None;
                        }
                        _ => {}
                    }
                } else if *creating_folder {
                    match key.code {
                        KeyCode::Esc => {
                            *creating_folder = false;
                            new_folder_name.clear();
                            *error = None;
                        }
                        KeyCode::Backspace => {
                            text_input::backspace(new_folder_name, new_folder_name_cursor);
                            *error = None;
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            text_input::apply_nav(
                                key.code,
                                new_folder_name,
                                new_folder_name_cursor,
                            );
                        }
                        KeyCode::Enter => {
                            let clean = new_folder_name.trim();
                            if clean.is_empty()
                                || clean.contains('/')
                                || clean == "."
                                || clean == ".."
                            {
                                *error = Some("Enter a valid folder name (no slashes)".to_string());
                            } else {
                                let target = current_dir.join(clean);
                                match std::fs::create_dir(&target) {
                                    Ok(()) => {
                                        *creating_folder = false;
                                        new_folder_name.clear();
                                        *current_dir = target;
                                        *selected = 0;
                                        match crate::projects::read_folder_entries_safe(
                                            current_dir,
                                            *show_hidden,
                                        ) {
                                            Ok(list) => {
                                                *entries = list;
                                                *error = None;
                                            }
                                            Err(err) => {
                                                entries.clear();
                                                *error = Some(err);
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        *error = Some(format!("Cannot create folder: {err}"));
                                    }
                                }
                            }
                        }
                        KeyCode::Char(c) if !ctrl && !alt => {
                            text_input::insert_char(new_folder_name, new_folder_name_cursor, c, 80);
                            *error = None;
                        }
                        _ => {}
                    }
                } else {
                    match key.code {
                        KeyCode::Esc => keep_open = false,
                        KeyCode::Up | KeyCode::Char('k') => {
                            *selected = selected.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if *selected + 1 < entries.len() {
                                *selected += 1;
                            }
                        }
                        KeyCode::PageUp => {
                            *selected = selected.saturating_sub(8);
                        }
                        KeyCode::PageDown => {
                            if !entries.is_empty() {
                                *selected = (*selected + 8).min(entries.len() - 1);
                            }
                        }
                        KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                            // "→" only ever goes deeper; Enter also follows "..".
                            if let Some(entry) = entries.get(*selected).cloned()
                                && (key.code == KeyCode::Enter || !entry.is_parent)
                            {
                                crate::projects::show_folder(
                                    entry.path,
                                    *show_hidden,
                                    current_dir,
                                    entries,
                                    selected,
                                    error,
                                );
                            }
                        }
                        KeyCode::Backspace | KeyCode::Left | KeyCode::Char('h') => {
                            if let Some(parent) = current_dir.parent().map(Path::to_path_buf)
                                && parent != *current_dir
                            {
                                crate::projects::show_folder(
                                    parent,
                                    *show_hidden,
                                    current_dir,
                                    entries,
                                    selected,
                                    error,
                                );
                            }
                        }
                        KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Char(' ') => {
                            action = Some(OverlayAction::ChooseProjectFolder(current_dir.clone()));
                        }
                        KeyCode::Char('n') | KeyCode::Char('N') => {
                            *creating_folder = true;
                            *editing_path = false;
                            new_folder_name.clear();
                            *new_folder_name_cursor = 0;
                            *error = None;
                        }
                        KeyCode::Char('.') => {
                            *show_hidden = !*show_hidden;
                            if let Ok(list) =
                                crate::projects::read_folder_entries_safe(current_dir, *show_hidden)
                            {
                                // Stay on the same folder if it is still listed.
                                let current = entries.get(*selected).map(|e| e.path.clone());
                                *selected =
                                    crate::projects::folder_start_row(&list, current.as_deref());
                                *entries = list;
                            }
                        }
                        KeyCode::Tab => {
                            *editing_path = true;
                            *path_input = current_dir.to_string_lossy().into_owned();
                            *path_cursor = path_input.chars().count();
                            *error = None;
                        }
                        KeyCode::Char('/') | KeyCode::Char('~') if !ctrl && !alt => {
                            *editing_path = true;
                            path_input.clear();
                            if let KeyCode::Char(c) = key.code {
                                path_input.push(c);
                            }
                            *path_cursor = path_input.chars().count();
                            *error = None;
                        }
                        KeyCode::Char(c)
                            if !ctrl
                                && !alt
                                && !matches!(
                                    c,
                                    'h' | 'j' | 'k' | 'l' | 'c' | 'C' | 'n' | 'N' | '.'
                                ) =>
                        {
                            *editing_path = true;
                            path_input.clear();
                            path_input.push(c);
                            *path_cursor = path_input.chars().count();
                            *error = None;
                        }
                        _ => {}
                    }
                }
            }
            Overlay::ProjectsList {
                selected,
                filter,
                filter_cursor,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                let indices = self.filtered_project_indices(filter);
                if *selected >= indices.len() && !indices.is_empty() {
                    *selected = indices.len() - 1;
                }
                match key.code {
                    KeyCode::Esc => {
                        if !filter.is_empty() {
                            filter.clear();
                            *filter_cursor = 0;
                            *selected = 0;
                        } else {
                            keep_open = false;
                        }
                    }
                    KeyCode::Up => {
                        *selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down => {
                        if *selected + 1 < indices.len() {
                            *selected += 1;
                        }
                    }
                    KeyCode::Backspace => {
                        text_input::backspace(filter, filter_cursor);
                        *selected = 0;
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete => {
                        text_input::apply_nav(key.code, filter, filter_cursor);
                        if key.code == KeyCode::Delete {
                            *selected = 0;
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(&pi) = indices.get(*selected) {
                            action = Some(OverlayAction::SelectProjectById(
                                self.projects[pi].id.clone(),
                            ));
                        } else {
                            action = Some(OverlayAction::OpenFolderPickerFromList);
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        text_input::insert_char(filter, filter_cursor, c, 60);
                        *selected = 0;
                    }
                    _ => {}
                }
            }
            Overlay::ToolbarScopePicker { selected, items } => match key.code {
                KeyCode::Esc => keep_open = false,
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if *selected + 1 < items.len() {
                        *selected += 1;
                    }
                }
                KeyCode::Enter => {
                    if let Some(item) = items.get(*selected) {
                        action = Some(OverlayAction::SelectToolbarScope(item.project_id.clone()));
                    }
                }
                _ => {}
            },
            Overlay::TaskManager { selected } => {
                let rows = self.task_manager_rows();
                let spawned = self.spawned_task_rows();
                let total = rows.len() + spawned.len();
                if *selected >= total {
                    *selected = total.saturating_sub(1);
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => keep_open = false,
                    KeyCode::Up | KeyCode::Char('k') => {
                        *selected = selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if *selected + 1 < total {
                            *selected += 1;
                        }
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') => {
                        self.request_system_stats();
                    }
                    KeyCode::Enter => {
                        if let Some(row) = rows.get(*selected) {
                            let target = format!("@task:{}", row.task_id);
                            self.overlay = None;
                            let _ = self.activate_nav_pseudo(&target);
                            self.needs_draw = true;
                            return;
                        } else if let Some(sp) = selected
                            .checked_sub(rows.len())
                            .and_then(|i| spawned.get(i))
                        {
                            let owner_tab = sp.owner_tab_id.clone();
                            self.open_spawned_task_tab(&owner_tab);
                            return;
                        }
                    }
                    KeyCode::Char('x') | KeyCode::Char('X') | KeyCode::Delete => {
                        if let Some(row) = rows.get(*selected) {
                            self.stop_task_from_manager(&row.task_id);
                            let remaining = self.task_manager_total_rows();
                            *selected = (*selected).min(remaining.saturating_sub(1));
                        } else if let Some(sp) = selected
                            .checked_sub(rows.len())
                            .and_then(|i| spawned.get(i))
                        {
                            self.stop_spawned_task_from_manager(sp.pid);
                            let remaining = self.task_manager_total_rows();
                            *selected = (*selected).min(remaining.saturating_sub(1));
                        }
                    }
                    _ => {}
                }
            }
            Overlay::CustomDialog {
                dialog_id,
                origin_tab,
                values,
                cursors,
                active_field,
                error,
            } => {
                let field_count = self
                    .custom_dialogs
                    .get(dialog_id)
                    .map(|d| d.fields.len())
                    .unwrap_or(0);
                let button_count = self
                    .custom_dialogs
                    .get(dialog_id)
                    .map(|d| d.buttons.len())
                    .unwrap_or(0);
                let total = field_count + button_count;
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if total == 0 {
                    keep_open = false;
                } else {
                    match key.code {
                        KeyCode::Esc => keep_open = false,
                        KeyCode::Tab | KeyCode::Down => {
                            *active_field = (*active_field + 1) % total;
                            *error = None;
                            self.overlay_follow_focus = true;
                        }
                        KeyCode::BackTab | KeyCode::Up => {
                            *active_field = if *active_field == 0 {
                                total - 1
                            } else {
                                *active_field - 1
                            };
                            *error = None;
                            self.overlay_follow_focus = true;
                        }
                        KeyCode::Enter => {
                            if *active_field < field_count {
                                *active_field = (*active_field + 1) % total;
                                self.overlay_follow_focus = true;
                            } else {
                                let button_index = *active_field - field_count;
                                action = Some(OverlayAction::RunDialogButton {
                                    dialog_id: dialog_id.clone(),
                                    button_index,
                                    values: values.clone(),
                                    origin_tab: origin_tab.clone(),
                                });
                            }
                        }
                        KeyCode::Backspace => {
                            if *active_field < field_count {
                                if let (Some(v), Some(c)) = (
                                    values.get_mut(*active_field),
                                    cursors.get_mut(*active_field),
                                ) {
                                    text_input::backspace(v, c);
                                }
                                *error = None;
                            }
                        }
                        KeyCode::Left
                        | KeyCode::Right
                        | KeyCode::Home
                        | KeyCode::End
                        | KeyCode::Delete => {
                            if *active_field < field_count
                                && let (Some(v), Some(c)) = (
                                    values.get_mut(*active_field),
                                    cursors.get_mut(*active_field),
                                )
                            {
                                let _ = text_input::apply_nav(key.code, v, c);
                            }
                        }
                        KeyCode::Char(c) if !ctrl && !alt && *active_field < field_count => {
                            if let (Some(v), Some(cur)) = (
                                values.get_mut(*active_field),
                                cursors.get_mut(*active_field),
                            ) {
                                text_input::insert_char(v, cur, c, 500);
                            }
                            *error = None;
                        }
                        _ => {}
                    }
                }
            }
            Overlay::ConfirmDialogCommand {
                action: pending_action,
                origin_tab,
                selected,
                restore,
                ..
            } => match key.code {
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    action = Some(OverlayAction::RestoreOverlay(restore.clone()));
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    action = Some(OverlayAction::RunDialogCommandConfirmed {
                        action: pending_action.clone(),
                        origin_tab: origin_tab.clone(),
                    });
                }
                KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab
                | KeyCode::BackTab
                | KeyCode::Char('h')
                | KeyCode::Char('l') => {
                    *selected = if *selected == 0 { 1 } else { 0 };
                }
                KeyCode::Enter => {
                    if *selected == 0 {
                        action = Some(OverlayAction::RunDialogCommandConfirmed {
                            action: pending_action.clone(),
                            origin_tab: origin_tab.clone(),
                        });
                    } else {
                        action = Some(OverlayAction::RestoreOverlay(restore.clone()));
                    }
                }
                _ => {}
            },
            Overlay::RemoteEditor {
                editing_id,
                kind,
                name,
                name_cursor,
                host,
                host_cursor,
                user,
                user_cursor,
                port,
                port_cursor,
                identity_file,
                identity_file_cursor,
                active_field,
                error,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Esc => keep_open = false,
                    KeyCode::Tab | KeyCode::Down => {
                        *active_field = (*active_field + 1) % 6;
                        *error = None;
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        *active_field = if *active_field == 0 {
                            5
                        } else {
                            *active_field - 1
                        };
                        *error = None;
                    }
                    KeyCode::Char(' ') if *active_field == 0 => {
                        *kind = kind.next();
                        *error = None;
                    }
                    KeyCode::Enter => {
                        match crate::remotes::validate_remote_fields(
                            name,
                            host,
                            user,
                            port,
                            identity_file,
                        ) {
                            Err((field, msg)) => {
                                *error = Some(msg);
                                *active_field = field;
                            }
                            Ok(_) => {
                                action = Some(OverlayAction::SaveRemote {
                                    editing_id: editing_id.clone(),
                                    kind: *kind,
                                    name: name.clone(),
                                    host: host.clone(),
                                    user: user.clone(),
                                    port: port.clone(),
                                    identity_file: identity_file.clone(),
                                });
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        match *active_field {
                            1 => text_input::backspace(name, name_cursor),
                            2 => text_input::backspace(host, host_cursor),
                            3 => text_input::backspace(user, user_cursor),
                            4 => text_input::backspace(port, port_cursor),
                            5 => text_input::backspace(identity_file, identity_file_cursor),
                            _ => {}
                        }
                        *error = None;
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete => match *active_field {
                        1 => {
                            text_input::apply_nav(key.code, name, name_cursor);
                        }
                        2 => {
                            text_input::apply_nav(key.code, host, host_cursor);
                        }
                        3 => {
                            text_input::apply_nav(key.code, user, user_cursor);
                        }
                        4 => {
                            text_input::apply_nav(key.code, port, port_cursor);
                        }
                        5 => {
                            text_input::apply_nav(key.code, identity_file, identity_file_cursor);
                        }
                        _ => {}
                    },
                    KeyCode::Char(c) if !ctrl && !alt => {
                        match *active_field {
                            0 => {}
                            1 => text_input::insert_char(name, name_cursor, c, 60),
                            2 => text_input::insert_char(host, host_cursor, c, 120),
                            3 => text_input::insert_char(user, user_cursor, c, 60),
                            4 if c.is_ascii_digit() => {
                                text_input::insert_char(port, port_cursor, c, 5);
                            }
                            5 => {
                                text_input::insert_char(identity_file, identity_file_cursor, c, 240)
                            }
                            _ => {}
                        }
                        *error = None;
                    }
                    _ => {}
                }
            }
            Overlay::ToolbarEditor {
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
                active_field,
                original_action,
                error,
            } => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                let all_tones = [
                    Tone::Accent,
                    Tone::Success,
                    Tone::Info,
                    Tone::Warning,
                    Tone::Danger,
                    Tone::Neutral,
                    Tone::Muted,
                ];
                match key.code {
                    KeyCode::Esc => keep_open = false,
                    KeyCode::Tab | KeyCode::Down => {
                        *active_field = (*active_field + 1) % 6;
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        *active_field = if *active_field == 0 {
                            5
                        } else {
                            *active_field - 1
                        };
                    }
                    KeyCode::Left | KeyCode::Right if ctrl => {
                        let icons = konsol_core::TOOLBAR_ICONS;
                        let current = konsol_core::resolve_toolbar_icon(icon_input).trim();
                        let back = key.code == KeyCode::Left;
                        let next = match icons.iter().position(|(_, g)| *g == current) {
                            Some(i) if back => (i + icons.len() - 1) % icons.len(),
                            Some(i) => (i + 1) % icons.len(),
                            None => 0,
                        };
                        *icon_input = icons[next].1.to_string();
                        *icon_input_cursor = icon_input.chars().count();
                        *active_field = 2;
                        *error = None;
                    }
                    KeyCode::Char(' ') if *active_field == 0 => {
                        *scope = match *scope {
                            ToolbarScope::Project => ToolbarScope::Global,
                            ToolbarScope::Global => ToolbarScope::Project,
                        };
                    }
                    KeyCode::Char(' ') if *active_field == 4 => {
                        let cur = all_tones.iter().position(|t| t == tone).unwrap_or(0);
                        *tone = all_tones[(cur + 1) % all_tones.len()];
                    }
                    KeyCode::Char(' ') if *active_field == 5 => {
                        *icon_only = !*icon_only;
                        *error = None;
                    }
                    KeyCode::Enter => {
                        let command_optional = matches!(
                            original_action,
                            Some(ActionSpec::OpenTab { .. } | ActionSpec::PermissionRespond { .. })
                        );
                        if label.trim().is_empty() {
                            *error = Some("Label must not be empty".to_string());
                            *active_field = 1;
                        } else if *icon_only
                            && icon_input.split('|').map(str::trim).all(|s| s.is_empty())
                        {
                            *error = Some("Icon-only button needs an icon glyph".to_string());
                            *active_field = 2;
                        } else if command.trim().is_empty() && !command_optional {
                            *error = Some("Command must not be empty".to_string());
                            *active_field = 3;
                        } else {
                            action = Some(OverlayAction::SaveToolbarButton {
                                editing_id: editing_id.clone(),
                                scope: *scope,
                                label: label.clone(),
                                icon_input: icon_input.clone(),
                                command: command.clone(),
                                tone: *tone,
                                icon_only: *icon_only,
                                original_action: original_action.clone(),
                            });
                        }
                    }
                    KeyCode::Backspace => {
                        match *active_field {
                            1 => text_input::backspace(label, label_cursor),
                            2 => text_input::backspace(icon_input, icon_input_cursor),
                            3 => text_input::backspace(command, command_cursor),
                            _ => {}
                        }
                        *error = None;
                    }
                    KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Home
                    | KeyCode::End
                    | KeyCode::Delete => match *active_field {
                        1 => {
                            text_input::apply_nav(key.code, label, label_cursor);
                        }
                        2 => {
                            text_input::apply_nav(key.code, icon_input, icon_input_cursor);
                        }
                        3 => {
                            text_input::apply_nav(key.code, command, command_cursor);
                        }
                        _ => {}
                    },
                    KeyCode::Char(c) if !ctrl && !alt => {
                        match *active_field {
                            1 => text_input::insert_char(label, label_cursor, c, 32),
                            2 => text_input::insert_char(icon_input, icon_input_cursor, c, 42),
                            3 => text_input::insert_char(command, command_cursor, c, 240),
                            _ => {}
                        }
                        *error = None;
                    }
                    _ => {}
                }
            }
        }

        if !keep_open {
            self.overlay = None;
            self.overlay_scroll = 0;
            return;
        }
        let keep_for_refresh = matches!(
            action,
            Some(OverlayAction::RefreshModels { .. })
                | Some(OverlayAction::InstallPlugin(_))
                | Some(OverlayAction::RefreshPlugins)
                | Some(OverlayAction::ApplyAccent(_))
                | Some(OverlayAction::ToggleMcpServer)
                | Some(OverlayAction::ApplyMcpPort(_))
                | Some(OverlayAction::ToggleAutoMode)
                | Some(OverlayAction::ToggleSystemStats)
                | Some(OverlayAction::ToggleUsageButton)
                | Some(OverlayAction::ToggleFeature(_))
                | Some(OverlayAction::RefreshUsage)
        );
        let consumed = action.is_some() && !keep_for_refresh;
        if !consumed {
            self.overlay = Some(overlay);
        }
        match action {
            Some(OverlayAction::Spawn(index)) => {
                self.overlay = None;
                self.spawn_from_picker(index);
            }
            Some(OverlayAction::Rename { target, value }) => {
                self.overlay = None;
                if !value.is_empty() {
                    match target {
                        RenameTarget::Tab(tab_id) => {
                            if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id)
                                && let Err(err) = self.rename_tab(idx, &value)
                            {
                                self.toast(err.to_string(), Tone::Danger);
                            }
                        }
                        RenameTarget::Orchestration(orch_id) => {
                            if let Err(err) = self.rename_orchestration(&orch_id, &value) {
                                self.toast(err.to_string(), Tone::Danger);
                            }
                        }
                        RenameTarget::Project(project_id) => {
                            if let Err(err) = self.rename_project(&project_id, &value) {
                                self.toast(err.to_string(), Tone::Danger);
                            }
                        }
                    }
                }
            }
            Some(OverlayAction::StartThread {
                name,
                agent,
                prompt,
                worktree,
            }) => {
                self.start_new_thread(name, agent, prompt, worktree);
            }
            Some(OverlayAction::CreateOrchestration { name, goal }) => {
                self.overlay = None;
                self.create_orchestration(name, if goal.is_empty() { None } else { Some(goal) });
            }
            Some(OverlayAction::AddOrchAgent { orch_id, agent }) => {
                self.overlay = None;
                self.add_agent_to_orchestration(&orch_id, &agent);
            }
            Some(OverlayAction::SetOrchRole {
                orch_id,
                agent_id,
                assignment,
            }) => {
                self.overlay = None;
                self.apply_orch_role(&orch_id, &agent_id, assignment);
            }
            Some(OverlayAction::SetOrchModel {
                orch_id,
                agent_id,
                model,
            }) => {
                self.overlay = None;
                self.apply_orch_model(&orch_id, &agent_id, model);
            }
            Some(OverlayAction::RefreshModels { agent_name }) => {
                self.trigger_model_discovery(&agent_name, true);
            }
            Some(OverlayAction::SetOrchEffort {
                orch_id,
                agent_id,
                effort,
            }) => {
                self.overlay = None;
                self.apply_orch_effort(&orch_id, &agent_id, effort);
            }
            Some(OverlayAction::SetOrchColor {
                orch_id,
                agent_id,
                color,
            }) => {
                self.overlay = None;
                self.apply_orch_color(&orch_id, &agent_id, color);
            }
            Some(OverlayAction::SaveOrchGoal { orch_id, goal }) => {
                self.overlay = None;
                if let Some(orch) = self.orchestrations.iter_mut().find(|o| o.id == orch_id) {
                    orch.goal = if goal.is_empty() { None } else { Some(goal) };
                    self.toast("Updated orchestration goal", Tone::Info);
                    self.persist_state(None, None);
                }
            }
            Some(OverlayAction::AddOrchGoal {
                orch_id,
                goal,
                edit_index,
            }) => {
                self.overlay = None;
                self.save_orch_backlog_goal(&orch_id, &goal, edit_index);
            }
            Some(OverlayAction::StartNextOrchGoal { orch_id, keep_lead }) => {
                self.overlay = None;
                self.start_next_orch_goal(&orch_id, keep_lead);
            }
            Some(OverlayAction::DeleteEntry(target)) => {
                self.overlay = None;
                match target {
                    DeleteTarget::Orchestration(orch_id) => self.delete_orchestration(&orch_id),
                    DeleteTarget::LegacyTask(task_id) => self.delete_legacy_task(&task_id),
                    DeleteTarget::Project(project_id) => self.remove_project(&project_id),
                }
            }
            Some(OverlayAction::ConfirmRemoveAgent { orch_id, agent_id }) => {
                self.overlay = None;
                self.remove_orch_agent_now(&orch_id, &agent_id);
            }
            Some(OverlayAction::DeleteRemote { remote_id }) => {
                self.overlay = None;
                self.remove_remote(&remote_id);
            }
            Some(OverlayAction::RunDialogButton {
                dialog_id,
                button_index,
                values,
                origin_tab,
            }) => {
                self.run_custom_dialog_button(&dialog_id, button_index, &values, origin_tab, false);
            }
            Some(OverlayAction::RunDialogCommandConfirmed { action, origin_tab }) => {
                self.overlay = None;
                self.overlay_scroll = 0;
                self.execute_dialog_action(action, origin_tab);
            }
            Some(OverlayAction::RestoreOverlay(restore)) => {
                self.overlay = restore.map(|b| *b);
                self.overlay_scroll = 0;
            }
            Some(OverlayAction::InstallPlugin(idx)) => {
                self.install_plugin(idx);
            }
            Some(OverlayAction::RefreshPlugins) => {
                self.refresh_plugins();
                self.toast("Refreshed ACP adapter availability", Tone::Info);
            }
            Some(OverlayAction::TerminalColors) => {
                self.run_action(crate::extras::Action::ColorDepths);
            }
            Some(OverlayAction::OpenPluginsFromSettings) => {
                self.open_plugins();
            }
            Some(OverlayAction::ApplyAccent(spec)) => {
                if let Err(err) = self.apply_theme_accent(&spec)
                    && let Some(Overlay::Settings { error, .. }) = self.overlay.as_mut()
                {
                    *error = Some(err);
                }
            }
            Some(OverlayAction::Color(target)) => self.pick_color(target),
            Some(OverlayAction::AskThemeReset) => self.confirm_theme_reset(),
            Some(OverlayAction::ToggleMcpServer) => {
                let next_enabled = !self.cfg.mcp.enabled;
                let port = self.cfg.mcp.port;
                if let Err(err) = self.apply_mcp_server_settings(next_enabled, port)
                    && let Some(Overlay::Settings { error, .. }) = self.overlay.as_mut()
                {
                    *error = Some(err);
                }
            }
            Some(OverlayAction::ApplyMcpPort(port)) => {
                if let Err(err) = self.apply_mcp_server_settings(true, port)
                    && let Some(Overlay::Settings { error, .. }) = self.overlay.as_mut()
                {
                    *error = Some(err);
                }
            }
            Some(OverlayAction::ToggleAutoMode) => {
                let next = !self.cfg.auto_mode;
                self.apply_auto_mode(next);
                if let Some(Overlay::Settings { selected, .. }) = self.overlay.as_mut() {
                    *selected = Row::AutoMode as usize;
                }
            }
            Some(OverlayAction::ToggleSystemStats) => {
                self.toggle_show_system_stats();
            }
            Some(OverlayAction::ToggleUsageButton) => {
                self.toggle_show_usage_button();
            }
            Some(OverlayAction::ToggleFeature(feature)) => self.toggle_feature(feature),
            Some(OverlayAction::RefreshUsage) => {
                self.usage_last_refresh = None;
                self.request_usage_refresh(true);
            }
            Some(OverlayAction::ChooseProjectFolder(path)) => {
                self.overlay = None;
                let pid = self.ensure_project_for_path(&path, true);
                self.select_project(&pid);
                self.toast(
                    format!("Opened project '{}'", folder_title_for_cwd(&path)),
                    Tone::Success,
                );
            }
            Some(OverlayAction::SelectProjectById(pid)) => {
                self.overlay = None;
                self.select_project(&pid);
            }
            Some(OverlayAction::SelectToolbarScope(project_id)) => {
                self.overlay = None;
                self.apply_toolbar_scope(project_id);
            }
            Some(OverlayAction::OpenFolderPickerFromList) => {
                self.open_folder_picker(None);
            }
            Some(OverlayAction::SaveToolbarButton {
                editing_id,
                scope,
                label,
                icon_input,
                command,
                tone,
                icon_only,
                original_action,
            }) => {
                self.overlay = None;
                if let Err(err) = self.save_toolbar_editor(
                    editing_id,
                    scope,
                    label,
                    icon_input,
                    command,
                    tone,
                    icon_only,
                    original_action,
                ) {
                    self.toast(err, Tone::Danger);
                }
            }
            Some(OverlayAction::SaveRemote {
                editing_id,
                kind,
                name,
                host,
                user,
                port,
                identity_file,
            }) => {
                self.overlay = None;
                if let Err(err) =
                    self.save_remote(editing_id, kind, name, host, user, port, identity_file)
                {
                    self.toast(err, Tone::Danger);
                }
            }
            Some(OverlayAction::ConfirmQuit { reopen }) => self.quit(reopen),
            None => {}
        }
    }

    /// Run the command of `Ctrl+B` + `c`.
    pub(crate) fn run_prefix_command(&mut self, c: char) {
        self.handle_prefix_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }

    fn handle_prefix_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) => match c.to_ascii_lowercase() {
                'c' => match self.active_project.clone() {
                    Some(project) => self.open_project_shell(&project),
                    None => self.new_shell_tab(),
                },
                'o' | 'a' => self.open_agent_picker(),
                't' => self.open_new_thread(),
                'x' => match self.close_tab(self.active) {
                    Ok(value) => {
                        if let Some(title) = value.get("title").and_then(Value::as_str) {
                            self.toast(format!("Closed tab '{title}'"), Tone::Muted);
                        }
                    }
                    Err(err) => self.toast(err.to_string(), Tone::Danger),
                },
                'r' => {
                    if let Some(orch_id) = self.active_orchestration.clone() {
                        self.open_rename_orchestration(&orch_id);
                    } else if let Some(tab) = self.tabs.get(self.active) {
                        let tab_id = tab.id.clone();
                        self.open_rename_tab(&tab_id);
                    }
                }
                'h' => self.set_focus(Focus::Left),
                'l' if c == 'L' => {
                    self.needs_full_redraw = true;
                    self.needs_draw = true;
                    self.toast("Refreshed screen", Tone::Info);
                }
                'l' => {
                    if self.hits.right_rect.is_some() {
                        self.set_focus(Focus::Right);
                    } else {
                        self.set_focus(Focus::Center);
                    }
                }
                'n' => self.select_relative(1),
                'w' if c == 'W' => self.open_worktrees(),
                'w' => self.jump_to_waiting(),
                'f' => self.open_search(),
                '/' => self.open_find(),
                'k' => self.open_links(),
                'v' => self.show_editor(),
                'i' => self.open_waiting_prompts(),
                'u' => self.run_action(crate::extras::Action::Turns),
                'g' => self.run_action(crate::extras::Action::GitHub),
                's' => self.open_schedules(),
                'e' => self.open_profiles(),
                'p' if key.modifiers.contains(KeyModifiers::SHIFT) || c == 'P' => {
                    self.open_plugins();
                }
                'p' => self.select_relative(-1),
                'y' if c == 'Y' => self.open_copied(),
                'y' => self.copy_selection_or_visible(),
                ',' => self.open_settings(),
                'z' => self.zoom = !self.zoom,
                '?' => self.overlay = Some(Overlay::Help),
                'm' => self.overlay = Some(Overlay::McpInfo),
                'q' => self.request_quit(),
                '[' => self.resize_panel(Side::Left, -2),
                ']' => self.resize_panel(Side::Left, 2),
                '{' => self.resize_panel(Side::Right, -2),
                '}' => self.resize_panel(Side::Right, 2),
                '1'..='9' => {
                    let idx = (c as u8 - b'1') as usize;
                    if idx < self.tabs.len() {
                        self.select_tab(idx);
                    } else {
                        self.toast(format!("No tab {}", idx + 1), Tone::Warning);
                    }
                }
                _ => {}
            },
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Left => self.set_focus(Focus::Left),
            KeyCode::Right => self.set_focus(Focus::Right),
            KeyCode::Up => self.select_relative(-1),
            KeyCode::Down => self.select_relative(1),
            _ => {}
        }
    }

    fn handle_panel_key(&mut self, side: Side, key: KeyEvent) {
        if side == Side::Left && self.file_row_key(key.code) {
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_panel_selection(side, -1),
            KeyCode::Down | KeyCode::Char('j') => self.move_panel_selection(side, 1),
            KeyCode::Enter => {
                if let Some(id) = self.panel_selected[side.index()].clone() {
                    self.activate_ui_action(&id);
                }
            }
            KeyCode::PageUp => self.scroll_panel(side, -6),
            KeyCode::PageDown => self.scroll_panel(side, 6),
            KeyCode::Home => {
                self.set_panel_scroll(side, 0);
                self.move_panel_selection_to_edge(side, true);
            }
            KeyCode::End => {
                let max = self.hits.max_scroll[side.index()];
                self.set_panel_scroll(side, max);
                self.move_panel_selection_to_edge(side, false);
            }
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Esc => self.set_focus(Focus::Center),
            _ => {}
        }
    }

    fn set_focus(&mut self, focus: Focus) {
        // Never move keyboard focus into a collapsed/hidden left sidebar.
        self.focus = if focus == Focus::Left && self.hits.left_rect.is_none() {
            Focus::Center
        } else {
            focus
        };
    }

    fn cycle_focus(&mut self, forward: bool) {
        let has_left = self.hits.left_rect.is_some();
        let has_right = self.hits.right_rect.is_some();
        let mut next = if forward {
            self.focus.next()
        } else {
            self.focus.prev()
        };
        for _ in 0..3 {
            if (next == Focus::Right && !has_right) || (next == Focus::Left && !has_left) {
                next = if forward { next.next() } else { next.prev() };
            } else {
                break;
            }
        }
        self.focus = next;
    }

    fn move_panel_selection(&mut self, side: Side, delta: i32) {
        let idx = side.index();
        let order = self.hits.action_order[idx].clone();
        if order.is_empty() {
            return;
        }
        let cur = self.panel_selected[idx]
            .as_ref()
            .and_then(|id| order.iter().position(|x| x == id))
            .unwrap_or(0) as i32;
        let next = (cur + delta).rem_euclid(order.len() as i32) as usize;
        let id = order[next].clone();
        self.panel_selected[idx] = Some(id.clone());
        self.ensure_selection_visible(side, &id);
    }

    fn move_panel_selection_to_edge(&mut self, side: Side, first: bool) {
        let idx = side.index();
        let Some(order) = self.hits.action_order[idx]
            .clone()
            .into_iter()
            .next_back()
            .map(|last| {
                if first {
                    self.hits.action_order[idx].first().cloned().unwrap_or(last)
                } else {
                    last
                }
            })
        else {
            return;
        };
        self.panel_selected[idx] = Some(order.clone());
        self.ensure_selection_visible(side, &order);
    }

    fn ensure_selection_visible(&mut self, side: Side, id: &str) {
        let idx = side.index();
        let Some((line, _)) = self.hits.action_positions[idx]
            .iter()
            .find(|(_, aid)| aid == id)
            .cloned()
        else {
            return;
        };
        let view_h = self.hits.view_height[idx];
        if view_h == 0 {
            return;
        }
        let mut scroll = self.hits.applied_scroll[idx];
        if line < scroll {
            scroll = line;
        } else if line >= scroll + view_h {
            scroll = line - view_h + 1;
        }
        scroll = scroll.min(self.hits.max_scroll[idx]);
        self.set_panel_scroll(side, scroll);
    }

    fn set_panel_scroll(&mut self, side: Side, scroll: u16) {
        let idx = side.index();
        let scroll = scroll.min(self.hits.max_scroll[idx]);
        self.hits.applied_scroll[idx] = scroll;
        if let Some(tab) = self.tabs.get_mut(self.active) {
            match side {
                Side::Left => tab.left.scroll = scroll,
                Side::Right => tab.right.scroll = scroll,
            }
        }
    }

    fn scroll_panel(&mut self, side: Side, delta: i16) {
        let idx = side.index();
        let current = self.hits.applied_scroll[idx] as i32;
        let max = self.hits.max_scroll[idx] as i32;
        let next = (current + delta as i32).clamp(0, max) as u16;
        self.set_panel_scroll(side, next);
    }

    fn forward_mouse_to_pty(&self, mouse: MouseEvent) -> bool {
        if !self.tab_in_front() {
            return false;
        }
        let Some(rect) = self.hits.center_rect else {
            return false;
        };
        let inner_x = rect.x.saturating_add(1);
        let inner_y = rect.y.saturating_add(1);
        let inner_r = rect.right().saturating_sub(1);
        let inner_b = rect.bottom().saturating_sub(1);
        let outside = mouse.column < inner_x
            || mouse.column >= inner_r
            || mouse.row < inner_y
            || mouse.row >= inner_b;
        // Like a real terminal, keep reporting a drag that left the pane (at its
        // edge), so agents can auto-scroll and always see the button release.
        let captured =
            self.pty_drag && matches!(mouse.kind, MouseEventKind::Drag(_) | MouseEventKind::Up(_));
        if inner_r <= inner_x || inner_b <= inner_y || (outside && !captured) {
            return false;
        }
        let Some(handle) = self
            .tabs
            .get(self.active)
            .and_then(|t| t.terminal.handle.as_ref())
        else {
            return false;
        };
        handle.send_mouse(
            mouse.kind,
            mouse.modifiers,
            mouse.column.clamp(inner_x, inner_r - 1) - inner_x,
            mouse.row.clamp(inner_y, inner_b - 1) - inner_y,
        )
    }

    /// Handles the mouse on the scrollbar; false if it is not about that.
    fn scroll_bar_mouse(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.bar_drag = None;
                if self.hits.scroll_bar.is_some_and(|r| r.contains(pos)) {
                    let Some(area) = self.hits.center_scroll else {
                        return false;
                    };
                    let Some((start, len)) = area.handle() else {
                        return false;
                    };
                    let row = pos.y - area.rect.y;
                    let on_handle = (start..start + len).contains(&row);
                    // Next to the handle, it jumps there first.
                    let taken = if on_handle { row - start } else { len / 2 };
                    self.bar_drag = Some(BarDrag::Handle(taken));
                    if !on_handle {
                        self.drag_scroll_bar(pos.y);
                    }
                } else if let Some(bar) = self.hits.scroll_arrows.filter(|r| r.contains(pos)) {
                    let Some(wheel) = self.tabs.get(self.active).map(|t| &t.terminal.wheel) else {
                        return false;
                    };
                    let grip = konsol_ui::Grip {
                        held: None,
                        up: wheel.part(),
                    };
                    let (grip, whole) = (grip.rows(bar), wheel.whole());
                    if grip.contains(&pos.y) {
                        self.bar_drag = Some(BarDrag::Wheel {
                            row: pos.y,
                            taken: pos.y - grip.start,
                            whole,
                        });
                    } else {
                        self.turn_wheel(if pos.y < grip.start { -3 } else { 3 });
                    }
                } else {
                    return false;
                }
                self.focus = Focus::Center;
                true
            }
            MouseEventKind::Drag(MouseButton::Left) if self.bar_drag.is_some() => {
                self.drag_scroll_bar(pos.y);
                true
            }
            MouseEventKind::Up(MouseButton::Left) => self.bar_drag.take().is_some(),
            _ => false,
        }
    }

    fn drag_scroll_bar(&mut self, y: u16) {
        match self.bar_drag {
            Some(BarDrag::Handle(taken)) => {
                let Some(area) = self.hits.center_scroll else {
                    return;
                };
                let start = y.saturating_sub(area.rect.y).saturating_sub(taken);
                // The row the handle is on already stands for many rows.
                if area.handle().is_some_and(|(now, _)| now == start) {
                    return;
                }
                let rows = area.top_at(start) as i64 - area.top as i64;
                if self.scroll_center(rows as i32) {
                    self.selection_follows_bottom = false;
                    self.needs_draw = true;
                }
            }
            Some(BarDrag::Wheel {
                row, taken, whole, ..
            }) => {
                let Some(bar) = self.hits.scroll_arrows.filter(|_| y != row) else {
                    return;
                };
                self.bar_drag = Some(BarDrag::Wheel {
                    row: y,
                    taken,
                    whole,
                });
                let part = konsol_ui::Grip::part_at(bar, y.saturating_sub(taken));
                self.turn_wheel_to(part, whole);
                self.needs_draw = true;
            }
            None => {}
        }
    }

    /// Up while the grip is held at the start of its way.
    fn held_grip(&self) -> i32 {
        let (Some(BarDrag::Wheel { row, taken, .. }), Some(bar)) =
            (self.bar_drag, self.hits.scroll_arrows)
        else {
            return 0;
        };
        let start = row.saturating_sub(taken);
        let end = konsol_ui::Grip::default().rows(bar).start;
        if start <= bar.y + 1 && start < end {
            -1
        } else {
            0
        }
    }

    /// Turn the mouse wheel once over the program in front.
    pub(crate) fn wheel_event(&mut self, up: bool) {
        let Some(inner) = self.hits.center_inner else {
            return;
        };
        let event = MouseEvent {
            kind: if up {
                MouseEventKind::ScrollUp
            } else {
                MouseEventKind::ScrollDown
            },
            column: inner.x + inner.width / 2,
            row: inner.y + inner.height / 2,
            modifiers: KeyModifiers::NONE,
        };
        self.mouse_scroll(event, up);
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let pos = Position::new(mouse.column, mouse.row);
        if self.overlay.is_some() {
            self.bar_drag = None;
            match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => self.handle_overlay_click(pos),
                MouseEventKind::ScrollUp => self.handle_overlay_scroll(true),
                MouseEventKind::ScrollDown => self.handle_overlay_scroll(false),
                // The dialog opened in the middle of a drag.
                MouseEventKind::Up(MouseButton::Left) if self.selecting_mouse => {
                    self.finish_selection();
                }
                MouseEventKind::Up(MouseButton::Left) if self.pty_drag => {
                    let _ = self.forward_mouse_to_pty(mouse);
                    self.pty_drag = false;
                }
                MouseEventKind::Drag(MouseButton::Left) => self.color_drag(Some(pos)),
                MouseEventKind::Up(MouseButton::Left) => self.color_drag(None),
                _ => {}
            }
            return;
        }
        if self.toolbar_drag.is_some() {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    if let Some(d) = self.toolbar_drag.as_mut()
                        && mouse.column != d.start_col
                    {
                        d.moved = true;
                    }
                    self.drag_toolbar_to(mouse.column);
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if let Some(drag) = self.toolbar_drag.take() {
                        if drag.changed {
                            self.persist_toolbar_scope(drag.scope);
                        } else if !drag.moved && self.toolbar_edit_mode {
                            self.open_toolbar_editor(drag.scope, Some(&drag.id));
                        }
                    }
                }
                MouseEventKind::Down(MouseButton::Left) => {}
                _ => {}
            }
            return;
        }
        if let Some((start_col, start_width)) = self.resizing_left {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) => {
                    let delta = mouse.column as i32 - start_col as i32;
                    let right_w = self.hits.right_rect.map(|r| r.width).unwrap_or(0);
                    let main_w = self.hits.left_rect.map(|r| r.width).unwrap_or(0)
                        + self.hits.center_rect.map(|r| r.width).unwrap_or(0)
                        + right_w;
                    let max_left = main_w.saturating_sub(26 + right_w).clamp(16, 46);
                    let next = (start_width as i32 + delta)
                        .clamp(16, 46)
                        .min(max_left as i32)
                        .max(16) as u16;
                    self.left_width = next;
                    self.needs_draw = true;
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    self.resizing_left = None;
                    self.cfg.ui.left_width = self.left_width;
                    self.persist_ui_widths();
                }
                _ => {}
            }
            return;
        }
        if self.scroll_bar_mouse(mouse) || self.editor_mouse(mouse) {
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Right) => {
                let button = self.hits.toolbar_hits.iter().find(|(r, _)| r.contains(pos));
                if let Some((scope, id)) = button
                    .and_then(|(_, token)| token.strip_prefix("@tb:")?.split_once(':'))
                    .and_then(|(scope, id)| Some((ToolbarScope::parse(scope)?, id.to_string())))
                {
                    self.open_button_menu(scope, &id);
                    return;
                }
                // Right-click on top bar tab -> rename tab
                if let Some((_, id)) = self.hits.tabs.iter().find(|(rect, _)| rect.contains(pos)) {
                    let id = id.clone();
                    self.open_rename_tab(&id);
                    return;
                }
                // Right-click on left sidebar shell or orchestration -> rename
                if let Some(action_id) = self
                    .hits
                    .action_at(Side::Left, mouse.column, mouse.row)
                    .map(str::to_string)
                {
                    if self.open_file_menu(&action_id) {
                        self.panel_selected[0] = Some(action_id);
                        return;
                    }
                    if let Some(tab_id) = action_id.strip_prefix("@tab:") {
                        self.open_rename_tab(tab_id);
                        return;
                    }
                    if let Some(orch_id) = action_id.strip_prefix("@orch:") {
                        self.open_rename_orchestration(orch_id);
                        return;
                    }
                    if let Some(project_id) = action_id.strip_prefix("@project:") {
                        self.open_rename_project(project_id);
                        return;
                    }
                    if let Some(remote_id) = action_id.strip_prefix("@remote:")
                        && let Some(remote) = self.remotes.iter().find(|r| r.id == remote_id)
                    {
                        let kind = remote.kind;
                        self.open_remote_editor(kind, Some(remote_id));
                        return;
                    }
                }
                if self.hits.center_rect.is_some_and(|rect| rect.contains(pos)) {
                    self.focus = Focus::Center;
                    let _ = self.forward_mouse_to_pty(mouse);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let inside_toolbar =
                    self.hits.toolbar_hits.iter().any(|(rect, _)| {
                        pos.y >= rect.y && pos.y < rect.y.saturating_add(rect.height)
                    });
                if self.toolbar_edit_mode && !inside_toolbar && self.toolbar_drag.is_none() {
                    self.toolbar_edit_mode = false;
                    self.toolbar_drag = None;
                    self.needs_draw = true;
                    self.toast("Action bar edit mode off", Tone::Muted);
                }
                if self.hits.left_toggle.is_some_and(|rect| rect.contains(pos)) {
                    self.toggle_left_sidebar();
                    return;
                }
                if self.hits.left_resize.is_some_and(|rect| rect.contains(pos)) {
                    self.resizing_left = Some((mouse.column, self.left_width));
                    self.clear_selection();
                    return;
                }
                // Close / delete buttons take priority over row selection / tab clicks.
                if let Some((_, target)) = self
                    .hits
                    .close_tab_rects
                    .iter()
                    .find(|(rect, _)| rect.contains(pos))
                {
                    let target = target.clone();
                    if let Some(orch_id) = target.strip_prefix("@orch:") {
                        self.request_delete_orchestration(orch_id);
                        return;
                    }
                    if let Some(task_id) = target.strip_prefix("@task:") {
                        self.request_delete_legacy_task(task_id);
                        return;
                    }
                    if let Some(remote_id) = target.strip_prefix("@remote:") {
                        self.request_delete_remote(remote_id);
                        return;
                    }
                    if let Some(proj_id) = target.strip_prefix("@hide-project:") {
                        self.hide_project(proj_id);
                        return;
                    }
                    if let Some(proj_id) = target.strip_prefix("@project:") {
                        self.request_delete_project(proj_id);
                        return;
                    }
                    if let Some(idx) = self.tabs.iter().position(|t| t.id == target) {
                        match self.close_tab(idx) {
                            Ok(_) => {}
                            Err(err) => self.toast(err.to_string(), Tone::Danger),
                        }
                    }
                    return;
                }
                if let Some((_, id)) = self.hits.tabs.iter().find(|(rect, _)| rect.contains(pos)) {
                    let id = id.clone();
                    if let Some(idx) = self.tabs.iter().position(|t| t.id == id) {
                        self.select_tab(idx);
                    }
                    return;
                }
                if self.hits.plus.is_some_and(|rect| rect.contains(pos)) {
                    self.open_agent_picker();
                    return;
                }
                if self.hits.update.is_some_and(|rect| rect.contains(pos)) {
                    self.open_updates();
                    return;
                }
                if self.hits.settings.is_some_and(|rect| rect.contains(pos)) {
                    self.open_settings();
                    return;
                }
                if self.hits.plugins.is_some_and(|rect| rect.contains(pos)) {
                    self.open_plugins();
                    return;
                }
                if self
                    .hits
                    .deployed_tasks
                    .is_some_and(|rect| rect.contains(pos))
                {
                    self.open_task_manager();
                    return;
                }
                if let Some((_, tok)) = self
                    .hits
                    .toolbar_hits
                    .iter()
                    .find(|(rect, _)| rect.contains(pos))
                {
                    let tok = tok.clone();
                    if tok == "@tb:usage" {
                        self.open_usage_dialog();
                    } else if tok == "@tb:clipboard" {
                        self.open_copied();
                    } else if tok == "@tb:info" {
                        self.overlay = Some(Overlay::ToolbarInfo);
                    } else if tok == "@tb:context" {
                        self.open_toolbar_scope_picker();
                    } else if tok == "@tb:edit" {
                        self.toggle_toolbar_edit_mode();
                    } else if tok == "@tb:add" {
                        let scope = if self.toolbar_project_index().is_some() {
                            ToolbarScope::Project
                        } else {
                            ToolbarScope::Global
                        };
                        self.open_toolbar_editor(scope, None);
                    } else if let Some(rest) = tok.strip_prefix("@tb:del:") {
                        if let Some((scope_s, id)) = rest.split_once(':')
                            && let Some(scope) = ToolbarScope::parse(scope_s)
                        {
                            self.delete_toolbar_button_from_ribbon(scope, id);
                        }
                    } else if let Some(rest) = tok.strip_prefix("@tb:")
                        && let Some((scope_s, id)) = rest.split_once(':')
                        && let Some(scope) = ToolbarScope::parse(scope_s)
                    {
                        if self.toolbar_edit_mode {
                            self.toolbar_drag = Some(ToolbarDrag {
                                scope,
                                id: id.to_string(),
                                start_col: mouse.column,
                                moved: false,
                                changed: false,
                            });
                            self.clear_selection();
                        } else {
                            self.invoke_toolbar_button(scope, id);
                        }
                    }
                    return;
                }
                for side in [Side::Left, Side::Right] {
                    if let Some(id) = self
                        .hits
                        .action_at(side, mouse.column, mouse.row)
                        .map(str::to_string)
                    {
                        self.clear_selection();
                        self.panel_selected[side.index()] = Some(id.clone());
                        self.focus = match side {
                            Side::Left => Focus::Left,
                            Side::Right => Focus::Right,
                        };
                        self.activate_ui_action(&id);
                        return;
                    }
                    let rect_opt = match side {
                        Side::Left => self.hits.left_rect,
                        Side::Right => self.hits.right_rect,
                    };
                    if rect_opt.is_some_and(|rect| rect.contains(pos)) {
                        self.clear_selection();
                        self.focus = match side {
                            Side::Left => Focus::Left,
                            Side::Right => Focus::Right,
                        };
                        return;
                    }
                }
                if self.hits.center_rect.is_some_and(|rect| rect.contains(pos)) {
                    self.focus = Focus::Center;
                    let force_select = mouse.modifiers.contains(KeyModifiers::SHIFT)
                        || mouse.modifiers.contains(KeyModifiers::ALT);
                    let in_inner = self.hits.center_inner.is_some_and(|r| r.contains(pos));
                    if mouse.modifiers.contains(KeyModifiers::CONTROL)
                        && let Some(url) = self.link_at(pos)
                    {
                        self.open_url(url);
                        return;
                    }
                    if !force_select
                        && let Some((_, token)) = self
                            .hits
                            .center_hits
                            .iter()
                            .find(|(rect, _)| rect.contains(pos))
                    {
                        let token = token.clone();
                        if in_inner {
                            self.begin_selection(mouse.column, mouse.row);
                        } else {
                            self.clear_selection();
                        }
                        if !self.handle_orchestration_click(&token) {
                            self.handle_project_click(&token);
                        }
                    } else if !force_select && self.forward_mouse_to_pty(mouse) {
                        self.clear_selection();
                        self.pty_drag = true;
                    } else if in_inner {
                        // Start native drag-to-select across shell, ACP transcript, or Orchestration.
                        self.begin_selection(mouse.column, mouse.row);
                    } else {
                        self.clear_selection();
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.selecting_mouse {
                    self.drag_pos = Some((mouse.column, mouse.row));
                    self.update_selection_end();
                } else {
                    let _ = self.forward_mouse_to_pty(mouse);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.selecting_mouse {
                    self.finish_selection();
                } else {
                    let _ = self.forward_mouse_to_pty(mouse);
                    self.pty_drag = false;
                }
            }
            MouseEventKind::ScrollUp => self.mouse_scroll(mouse, true),
            MouseEventKind::ScrollDown => self.mouse_scroll(mouse, false),
            MouseEventKind::Down(MouseButton::Middle)
            | MouseEventKind::Up(_)
            | MouseEventKind::Drag(_)
            | MouseEventKind::Moved => {
                let _ = self.forward_mouse_to_pty(mouse);
            }
            _ => {}
        }
    }

    fn handle_overlay_scroll(&mut self, up: bool) {
        if self.palette_scroll(up) {
            return;
        }
        let plugins_len = self.plugins.len();
        let task_manager_len = if matches!(self.overlay, Some(Overlay::TaskManager { .. })) {
            self.task_manager_total_rows()
        } else {
            0
        };
        let Some(overlay) = self.overlay.as_mut() else {
            return;
        };
        match overlay {
            Overlay::OrchModelPicker {
                selected,
                models,
                filter,
                custom_mode,
                ..
            } if !*custom_mode => {
                let total = filter_model_list(models, filter).len() + 1; // + Custom model...
                let max_idx = total.saturating_sub(1);
                let step = if total > 15 { 3 } else { 1 };
                if up {
                    *selected = selected.saturating_sub(step);
                } else {
                    *selected = (*selected + step).min(max_idx);
                }
            }
            Overlay::AgentPicker { selected, len } => {
                let max_idx = len.saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::OrchAddAgent {
                selected, agents, ..
            } => {
                let max_idx = agents.len().saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::OrchRolePicker {
                selected,
                custom_mode,
                ..
            } if !*custom_mode => {
                let max_idx = 6usize; // 6 presets + Custom
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::OrchEffortPicker { selected, .. } => {
                let max_idx = EffortLevel::ALL.len().saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::OrchColorPicker { selected, .. } => {
                let max_idx = AgentColor::ALL.len();
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::Plugins { selected } => {
                let max_idx = plugins_len.saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::Settings {
                selected,
                editing_port,
                ..
            } if !*editing_port => {
                let step = if up { -1 } else { 1 };
                *selected = settings::neighbor(*selected, step, &Feature::pages());
            }
            Overlay::FolderPicker {
                entries,
                selected,
                creating_folder: false,
                ..
            } => {
                let max_idx = entries.len().saturating_sub(1);
                let step = if entries.len() > 15 { 3 } else { 1 };
                if up {
                    *selected = selected.saturating_sub(step);
                } else {
                    *selected = (*selected + step).min(max_idx);
                }
            }
            Overlay::ToolbarScopePicker { selected, items } => {
                let max_idx = items.len().saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::ProjectsList {
                selected, filter, ..
            } => {
                let count = self
                    .projects
                    .iter()
                    .filter(|p| {
                        let q = filter.trim().to_ascii_lowercase();
                        q.is_empty()
                            || p.name.to_ascii_lowercase().contains(&q)
                            || p.path.to_ascii_lowercase().contains(&q)
                    })
                    .count();
                let max_idx = count.saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::OrchNextGoal { selected, .. } => {
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(2);
                }
            }
            Overlay::NewThread(state) if state.step == NewThreadStep::Agent => {
                let max_idx = state.agents.len().saturating_sub(1);
                if up {
                    state.agent_idx = state.agent_idx.saturating_sub(1);
                } else {
                    state.agent_idx = (state.agent_idx + 1).min(max_idx);
                }
            }
            Overlay::TaskManager { selected } => {
                let max_idx = task_manager_len.saturating_sub(1);
                if up {
                    *selected = selected.saturating_sub(1);
                } else {
                    *selected = (*selected + 1).min(max_idx);
                }
            }
            Overlay::CustomDialog { .. } => {
                self.overlay_follow_focus = false;
                if up {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(1);
                } else {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(1);
                }
            }
            Overlay::Usage => {
                if up {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(2);
                } else {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(2);
                }
            }
            Overlay::Help | Overlay::McpInfo => {
                if up {
                    self.overlay_scroll = self.overlay_scroll.saturating_sub(3);
                } else {
                    self.overlay_scroll = self.overlay_scroll.saturating_add(3);
                }
            }
            _ => {}
        }
    }

    fn handle_overlay_click(&mut self, pos: Position) {
        let Some((rect, token)) = self
            .hits
            .overlay_hits
            .iter()
            .find(|(rect, _)| rect.contains(pos))
            .cloned()
        else {
            return;
        };
        if self.palette_click(&token)
            || self.color_click(&token, rect, pos)
            || self.update_click(&token)
        {
            return;
        }
        if token == "@quit:ok" {
            if let Some(Overlay::ConfirmQuit { reopen, .. }) = self.overlay {
                self.quit(reopen);
            }
        } else if token == "@quit:reopen" {
            if let Some(Overlay::ConfirmQuit {
                reopen: Some(reopen),
                ..
            }) = self.overlay.as_mut()
            {
                *reopen = !*reopen;
            }
        } else if token == "@quit:cancel" {
            self.overlay = None;
        } else if token == "@del-orch:confirm" {
            let confirmed = match self.overlay.as_mut() {
                Some(Overlay::ConfirmDeleteOrchestration {
                    target,
                    confirm_input,
                    error,
                    ..
                }) => {
                    if confirm_input.trim().eq_ignore_ascii_case("delete") {
                        Some(target.clone())
                    } else {
                        *error = Some("Type \"delete\" to confirm".to_string());
                        None
                    }
                }
                _ => None,
            };
            if let Some(target) = confirmed {
                self.overlay = None;
                match target {
                    DeleteTarget::Orchestration(orch_id) => self.delete_orchestration(&orch_id),
                    DeleteTarget::LegacyTask(task_id) => self.delete_legacy_task(&task_id),
                    DeleteTarget::Project(project_id) => self.remove_project(&project_id),
                }
            }
        } else if token == "@del-orch:cancel" {
            self.overlay = None;
        } else if token == "@dlgcmd:confirm" {
            if let Some(Overlay::ConfirmDialogCommand {
                action, origin_tab, ..
            }) = self.overlay.take()
            {
                self.execute_dialog_action(action, origin_tab);
                self.needs_draw = true;
            }
        } else if token == "@dlgcmd:cancel" {
            if let Some(Overlay::ConfirmDialogCommand { restore, .. }) = self.overlay.take() {
                self.overlay = restore.map(|b| *b);
                self.overlay_scroll = 0;
                self.needs_draw = true;
            }
        } else if let Some(idx) = token
            .strip_prefix("@dialog:field:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(Overlay::CustomDialog { active_field, .. }) = self.overlay.as_mut() {
                *active_field = idx;
            }
            self.overlay_follow_focus = true;
        } else if let Some(idx) = token
            .strip_prefix("@dialog:btn:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let data = match &self.overlay {
                Some(Overlay::CustomDialog {
                    dialog_id,
                    origin_tab,
                    values,
                    ..
                }) => Some((dialog_id.clone(), origin_tab.clone(), values.clone())),
                _ => None,
            };
            if let Some((dialog_id, origin_tab, values)) = data {
                self.overlay_follow_focus = true;
                self.run_custom_dialog_button(&dialog_id, idx, &values, origin_tab, false);
            }
        } else if let Some(task_id) = token.strip_prefix("@tm:open:") {
            self.overlay = None;
            let target = format!("@task:{task_id}");
            let _ = self.activate_nav_pseudo(&target);
            self.needs_draw = true;
        } else if let Some(task_id) = token.strip_prefix("@tm:kill:") {
            self.stop_task_from_manager(task_id);
        } else if let Some(tab_id) = token.strip_prefix("@tm:spawned:open:") {
            self.open_spawned_task_tab(tab_id);
        } else if let Some(pid) = token
            .strip_prefix("@tm:spawned:kill:")
            .and_then(|s| s.parse::<u32>().ok())
        {
            self.stop_spawned_task_from_manager(pid);
        } else if token == "@remote-del:confirm" {
            if let Some(Overlay::ConfirmDeleteRemote { remote_id, .. }) = self.overlay.take() {
                self.remove_remote(&remote_id);
            }
        } else if token == "@remote-del:cancel" {
            self.overlay = None;
        } else if token == "@rm-agent:confirm" {
            if let Some(Overlay::ConfirmRemoveAgent {
                orch_id, agent_id, ..
            }) = self.overlay.take()
            {
                self.remove_orch_agent_now(&orch_id, &agent_id);
            }
        } else if token == "@rm-agent:cancel" {
            self.overlay = None;
        } else if let Some(index) = token
            .strip_prefix("@plugin:install:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(Overlay::Plugins { selected }) = self.overlay.as_mut() {
                *selected = index;
            }
            self.install_plugin(index);
        } else if let Some(index) = token
            .strip_prefix("@picker:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            self.overlay = None;
            self.spawn_from_picker(index);
        } else if let Some(index) = token
            .strip_prefix("@dialog-agent:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let enabled = self
                .tabs
                .get(self.active)
                .map(|tab| self.in_git_repo(&tab.workspace))
                .unwrap_or(false);
            if let Some(Overlay::NewThread(state)) = self.overlay.as_mut()
                && index < state.agents.len()
            {
                state.agent_idx = index;
                state.step = NewThreadStep::Prompt;
                state.worktree_enabled = enabled;
                state.worktree = enabled;
                state.error = None;
            }
        } else if let Some(index) = token
            .strip_prefix("@orch-add:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(Overlay::OrchAddAgent {
                orch_id, agents, ..
            }) = self.overlay.take()
                && let Some(agent) = agents.get(index).cloned()
            {
                self.add_agent_to_orchestration(&orch_id, &agent);
            }
        } else if let Some(index) = token
            .strip_prefix("@orch-role:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let presets = AgentAssignment::built_in_presets();
            if index < presets.len() {
                if let Some(Overlay::OrchRolePicker {
                    orch_id, agent_id, ..
                }) = self.overlay.take()
                {
                    self.apply_orch_role(&orch_id, &agent_id, presets[index].clone());
                }
            } else if let Some(Overlay::OrchRolePicker {
                selected,
                custom_mode,
                custom_field,
                custom_title,
                custom_title_cursor,
                custom_instructions,
                custom_instructions_cursor,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = presets.len();
                *custom_mode = true;
                *custom_field = 0;
                *custom_title_cursor = custom_title.chars().count();
                *custom_instructions_cursor = custom_instructions.chars().count();
                *error = None;
            }
        } else if let Some(index) = token
            .strip_prefix("@orch-model:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let filtered_len = match &self.overlay {
                Some(Overlay::OrchModelPicker { models, filter, .. }) => {
                    filter_model_list(models, filter).len()
                }
                _ => 0,
            };
            if index >= filtered_len {
                if let Some(Overlay::OrchModelPicker {
                    selected,
                    custom_mode,
                    custom_value,
                    custom_value_cursor,
                    ..
                }) = self.overlay.as_mut()
                {
                    *selected = filtered_len;
                    *custom_mode = true;
                    *custom_value_cursor = custom_value.chars().count();
                }
            } else if let Some(Overlay::OrchModelPicker {
                orch_id,
                agent_id,
                models,
                filter,
                ..
            }) = self.overlay.take()
            {
                let picked = filter_model_list(&models, &filter)
                    .get(index)
                    .map(|s| (*s).to_string());
                if let Some(picked) = picked {
                    self.apply_orch_model(
                        &orch_id,
                        &agent_id,
                        if picked == "default" {
                            None
                        } else {
                            Some(picked)
                        },
                    );
                }
            }
        } else if let Some(index) = token
            .strip_prefix("@orch-effort:")
            .and_then(|s| s.parse::<usize>().ok())
            && let Some(Overlay::OrchEffortPicker {
                orch_id, agent_id, ..
            }) = self.overlay.take()
            && let Some(effort) = EffortLevel::ALL.get(index).copied()
        {
            self.apply_orch_effort(&orch_id, &agent_id, effort);
        } else if let Some(index) = token
            .strip_prefix("@orch-color:")
            .and_then(|s| s.parse::<usize>().ok())
            && let Some(Overlay::OrchColorPicker {
                orch_id, agent_id, ..
            }) = self.overlay.take()
        {
            match AgentColor::ALL.get(index) {
                Some(color) => self.apply_orch_color(&orch_id, &agent_id, *color),
                None => self.pick_color(ColorTarget::Agent {
                    orch: orch_id,
                    agent: agent_id,
                }),
            }
        } else if let Some(idx) = token
            .strip_prefix("@settings:accent:")
            .and_then(|s| s.parse::<usize>().ok())
            && let Some(&preset) = ThemeAccentPreset::ALL.get(idx)
        {
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = idx;
                *editing_port = false;
                *error = None;
            }
            let _ = self.apply_theme_accent(preset.as_str());
        } else if token == "@settings:hex" {
            self.pick_color(ColorTarget::Accent);
        } else if token == "@settings:nav-color" {
            self.pick_color(ColorTarget::Navigation);
        } else if token == "@settings:bg-color" {
            self.pick_color(ColorTarget::Background);
        } else if token == "@settings:reset-theme" {
            self.confirm_theme_reset();
        } else if token == "@settings:system-stats" {
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = Row::SystemStats as usize;
                *editing_port = false;
                *error = None;
            }
            self.toggle_show_system_stats();
        } else if token == "@settings:usage-button" {
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = Row::UsageButton as usize;
                *editing_port = false;
                *error = None;
            }
            self.toggle_show_usage_button();
        } else if token == "@settings:mcp-toggle" {
            let next_enabled = !self.cfg.mcp.enabled;
            let port = self.cfg.mcp.port;
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = Row::Server as usize;
                *editing_port = false;
                *error = None;
            }
            if let Err(err) = self.apply_mcp_server_settings(next_enabled, port)
                && let Some(Overlay::Settings { error, .. }) = self.overlay.as_mut()
            {
                *error = Some(err);
            }
        } else if token == "@settings:auto-mode" {
            let next = !self.cfg.auto_mode;
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = Row::AutoMode as usize;
                *editing_port = false;
                *error = None;
            }
            self.apply_auto_mode(next);
        } else if token == "@settings:mcp-port" {
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                mcp_port_input,
                mcp_port_cursor,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = Row::Port as usize;
                *editing_port = true;
                *mcp_port_cursor = mcp_port_input.chars().count();
                *error = None;
            }
        } else if let Some((i, feature)) = token
            .strip_prefix("@settings:feature:")
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|i| Some((i, *Feature::ALL.get(i)?)))
        {
            if let Some(Overlay::Settings { selected, .. }) = self.overlay.as_mut() {
                *selected = settings::SWITCHES + i;
            }
            self.toggle_feature(feature);
        } else if let Some(page) = token
            .strip_prefix("@settings:page:")
            .and_then(|s| settings::Page::ALL.get(s.parse::<usize>().ok()?))
        {
            let port = self.cfg.mcp.port.to_string();
            if let Some(Overlay::Settings {
                selected,
                editing_port,
                mcp_port_input,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *selected = settings::rows(*page, &Feature::pages())[0];
                *editing_port = false;
                *mcp_port_input = port;
                *error = None;
            }
        } else if token == "@settings:terminal-colors" {
            self.run_action(crate::extras::Action::ColorDepths);
        } else if token == "@settings:plugins" {
            self.open_plugins();
        } else if token == "@fp:path" {
            if let Some(Overlay::FolderPicker {
                creating_folder,
                current_dir,
                path_input,
                path_cursor,
                editing_path,
                error,
                ..
            }) = self.overlay.as_mut()
                && !*creating_folder
            {
                *editing_path = true;
                *path_input = current_dir.to_string_lossy().into_owned();
                *path_cursor = path_input.chars().count();
                *error = None;
            }
        } else if let Some(idx) = token
            .strip_prefix("@fp:row:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(Overlay::FolderPicker {
                selected,
                entries,
                current_dir,
                show_hidden,
                error,
                ..
            }) = self.overlay.as_mut()
                && idx < entries.len()
            {
                if *selected == idx {
                    let target = entries[idx].path.clone();
                    crate::projects::show_folder(
                        target,
                        *show_hidden,
                        current_dir,
                        entries,
                        selected,
                        error,
                    );
                } else {
                    *selected = idx;
                }
            }
        } else if token == "@fp:go" {
            if let Some(Overlay::FolderPicker {
                selected,
                entries,
                current_dir,
                show_hidden,
                error,
                ..
            }) = self.overlay.as_mut()
                && let Some(entry) = entries.get(*selected).cloned()
            {
                crate::projects::show_folder(
                    entry.path,
                    *show_hidden,
                    current_dir,
                    entries,
                    selected,
                    error,
                );
            }
        } else if token == "@fp:choose" {
            if let Some(Overlay::FolderPicker { current_dir, .. }) = self.overlay.take() {
                let pid = self.ensure_project_for_path(&current_dir, true);
                self.select_project(&pid);
                self.toast(
                    format!("Opened project '{}'", folder_title_for_cwd(&current_dir)),
                    Tone::Success,
                );
            }
        } else if token == "@fp:mkdir" {
            if let Some(Overlay::FolderPicker {
                creating_folder,
                new_folder_name,
                new_folder_name_cursor,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *creating_folder = true;
                new_folder_name.clear();
                *new_folder_name_cursor = 0;
                *error = None;
            }
        } else if token == "@fp:cancel" || token == "@tbed:cancel" {
            self.overlay = None;
        } else if token == "@plist:new" {
            self.open_folder_picker(None);
        } else if let Some(idx) = token
            .strip_prefix("@plist:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let maybe_pid = if let Some(Overlay::ProjectsList { filter, .. }) = &self.overlay {
                let indices = self.filtered_project_indices(filter);
                indices.get(idx).map(|&pi| self.projects[pi].id.clone())
            } else {
                None
            };
            if let Some(pid) = maybe_pid {
                self.overlay = None;
                self.select_project(&pid);
            }
        } else if token == "@orch-goal:save" {
            if let Some(Overlay::OrchAddGoal {
                orch_id,
                value,
                edit_index,
                ..
            }) = self.overlay.take()
            {
                self.save_orch_backlog_goal(&orch_id, &value, edit_index);
            }
        } else if token == "@orch-goal:cancel" {
            self.overlay = None;
        } else if let Some(idx) = token
            .strip_prefix("@orch-next:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let orch_id = if let Some(Overlay::OrchNextGoal { orch_id, .. }) = &self.overlay {
                Some(orch_id.clone())
            } else {
                None
            };
            if let Some(orch_id) = orch_id {
                self.overlay = None;
                match idx {
                    0 => self.start_next_orch_goal(&orch_id, false),
                    1 => self.start_next_orch_goal(&orch_id, true),
                    _ => {}
                }
            }
        } else if let Some(idx) = token
            .strip_prefix("@tbscope:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            let pid = if let Some(Overlay::ToolbarScopePicker { items, .. }) = &self.overlay {
                items.get(idx).map(|it| it.project_id.clone())
            } else {
                None
            };
            if let Some(pid) = pid {
                self.overlay = None;
                self.apply_toolbar_scope(pid);
            }
        } else if token == "@remote-ed:save" {
            let data = match &self.overlay {
                Some(Overlay::RemoteEditor {
                    editing_id,
                    kind,
                    name,
                    host,
                    user,
                    port,
                    identity_file,
                    ..
                }) => Some((
                    editing_id.clone(),
                    *kind,
                    name.clone(),
                    host.clone(),
                    user.clone(),
                    port.clone(),
                    identity_file.clone(),
                )),
                _ => None,
            };
            if let Some((editing_id, kind, name, host, user, port, identity_file)) = data {
                match crate::remotes::validate_remote_fields(
                    &name,
                    &host,
                    &user,
                    &port,
                    &identity_file,
                ) {
                    Err((field, msg)) => {
                        if let Some(Overlay::RemoteEditor {
                            active_field,
                            error,
                            ..
                        }) = self.overlay.as_mut()
                        {
                            *active_field = field;
                            *error = Some(msg);
                        }
                    }
                    Ok(_) => {
                        self.overlay = None;
                        let _ = self.save_remote(
                            editing_id,
                            kind,
                            name,
                            host,
                            user,
                            port,
                            identity_file,
                        );
                    }
                }
            }
        } else if token == "@remote-ed:cancel" {
            self.overlay = None;
        } else if let Some(idx) = token
            .strip_prefix("@remote-ed:field:")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if let Some(Overlay::RemoteEditor {
                active_field,
                kind,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *active_field = idx.min(5);
                if idx == 0 {
                    *kind = kind.next();
                }
                *error = None;
            }
        } else if let Some(name) = token.strip_prefix("@tbed:icon:") {
            if let Some(Overlay::ToolbarEditor {
                icon_input,
                icon_input_cursor,
                active_field,
                error,
                ..
            }) = self.overlay.as_mut()
            {
                *icon_input = konsol_core::resolve_toolbar_icon(name).to_string();
                *icon_input_cursor = icon_input.chars().count();
                *active_field = 2;
                *error = None;
            }
        } else if token == "@tbed:save"
            && let Some(Overlay::ToolbarEditor {
                editing_id,
                scope,
                label,
                icon_input,
                command,
                tone,
                icon_only,
                original_action,
                ..
            }) = self.overlay.take()
            && let Err(err) = self.save_toolbar_editor(
                editing_id.clone(),
                scope,
                label.clone(),
                icon_input.clone(),
                command.clone(),
                tone,
                icon_only,
                original_action.clone(),
            )
        {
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
                active_field: 1,
                original_action,
                error: Some(err),
            });
        }
    }

    fn mouse_scroll(&mut self, mouse: MouseEvent, up: bool) {
        let pos = Position::new(mouse.column, mouse.row);
        if self.hits.center_rect.is_some_and(|rect| rect.contains(pos)) {
            let rows = if up { -3 } else { 3 };
            if self.active_orchestration.is_some() || self.active_project.is_some() {
                self.scroll_center(rows);
                return;
            }
            if self.tab_in_front() {
                self.count_wheel(up);
            }
            if self.forward_mouse_to_pty(mouse) {
                return;
            }
            if let Some(handle) = self
                .tabs
                .get(self.active)
                .and_then(|tab| tab.terminal.handle.as_ref())
            {
                {
                    let (alt_screen, app_cursor) =
                        handle.with_screen(|s| (s.alternate_screen(), s.application_cursor()));
                    if alt_screen {
                        let seq: &[u8] = match (up, app_cursor) {
                            (true, true) => b"\x1bOA",
                            (true, false) => b"\x1b[A",
                            (false, true) => b"\x1bOB",
                            (false, false) => b"\x1b[B",
                        };
                        for _ in 0..3 {
                            let _ = handle.write(seq);
                        }
                        return;
                    }
                }
            }
            if self.scroll_center(rows) {
                self.selection_follows_bottom = false;
            }
            return;
        }
        for side in [Side::Left, Side::Right] {
            let rect_opt = match side {
                Side::Left => self.hits.left_rect,
                Side::Right => self.hits.right_rect,
            };
            if rect_opt.is_some_and(|rect| rect.contains(pos)) {
                let idx = side.index();
                let current = self.hits.applied_scroll[idx] as i32;
                let max = self.hits.max_scroll[idx] as i32;
                let next = (current + if up { -3 } else { 3 }).clamp(0, max) as u16;
                self.set_panel_scroll(side, next);
                return;
            }
        }
    }

    // ------------------------------------------------------------------
    // Snapshots
    // ------------------------------------------------------------------

    fn agents_json(&self) -> Value {
        Value::Array(
            self.cfg
                .agents
                .iter()
                .map(|(name, agent)| {
                    let acp_available = agent
                        .acp_command
                        .as_deref()
                        .filter(|c| !c.trim().is_empty())
                        .is_some_and(|c| self.program_available(c));
                    let resolved_cmd = if agent.is_shell_like() {
                        "$SHELL".to_string()
                    } else {
                        self.resolve_agent_command(name, &agent.command)
                    };
                    json!({
                        "name": name,
                        "command": resolved_cmd,
                        "args": agent.args,
                        "description": agent.description,
                        "startup_delay_ms": agent.startup_delay_ms,
                        "runtime": agent.runtime.as_str(),
                        "acp_command": agent.acp_command,
                        "acp_args": agent.acp_args,
                        "acp_available": acp_available,
                        "mcp_inject": agent.mcp_inject,
                        "available": agent.is_shell_like() || self.program_available(&resolved_cmd) || acp_available,
                    })
                })
                .collect(),
        )
    }

    fn tabs_json(&self) -> Value {
        Value::Array(
            self.tabs
                .iter()
                .enumerate()
                .map(|(i, tab)| {
                    let rt = tab.terminal.handle.as_ref().map(|h| h.runtime());
                    let is_acp = tab.terminal.is_acp();
                    json!({
                        "id": tab.id,
                        "index": i + 1,
                        "title": tab.title,
                        "active": i == self.active,
                        "workspace": tab.workspace.to_string_lossy(),
                        "scrollback_offset": tab.scrollback,
                        "terminal": {
                            "id": tab.terminal.id,
                            "program": tab.terminal.program_label,
                            "agent": tab.terminal.agent,
                            "runtime": if is_acp { "acp" } else { "pty" },
                            "acp_session_id": tab.terminal.acp_session_id,
                            "transcript_entries": tab.terminal.transcript.len(),
                            "alive": tab.terminal.is_alive(),
                            "busy": tab.terminal.is_busy(),
                            "exit_code": tab.terminal.exit_code(),
                            "bytes_read": rt.as_ref().map(|r| r.bytes_read).unwrap_or(0),
                            "task_id": tab.terminal.task_id,
                        },
                        "left": { "title": tab.left.title, "widgets": tab.left.widgets },
                        "right": { "title": tab.right.title, "widgets": tab.right.widgets },
                    })
                })
                .collect(),
        )
    }

    pub fn tab_list_json(&self) -> Value {
        json!({ "tabs": self.tabs_json(), "active_tab": self.tabs.get(self.active).map(|t| t.id.clone()) })
    }

    fn overlay_json(&self) -> Value {
        match &self.overlay {
            None => Value::Null,
            Some(Overlay::Help) => json!("help"),
            Some(Overlay::AgentPicker { .. }) => json!("agent_picker"),
            Some(Overlay::Rename { .. }) => json!("rename"),
            Some(Overlay::McpInfo) => json!("mcp_info"),
            Some(Overlay::Palette(p)) => json!({ "kind": "list", "title": p.title }),
            Some(Overlay::Color(_)) => json!("color_picker"),
            Some(Overlay::Update { .. }) => json!("update"),
            Some(Overlay::Form(f)) => json!({ "kind": "form", "title": f.title }),
            Some(Overlay::ConfirmQuit { selected, reopen }) => json!({
                "kind": "confirm_quit",
                "selected": if *selected == 0 { "ok" } else { "cancel" },
                "reopen_tabs": reopen,
            }),
            Some(Overlay::NewThread(state)) => json!({
                "kind": "new_thread",
                "step": match state.step {
                    NewThreadStep::Name => "name",
                    NewThreadStep::Agent => "agent",
                    NewThreadStep::Prompt => "prompt",
                },
                "name": state.name,
                "agents": state.agents,
                "worktree": state.worktree,
                "worktree_enabled": state.worktree_enabled,
            }),
            Some(Overlay::NewOrchestration {
                step, name, goal, ..
            }) => json!({
                "kind": "new_orchestration",
                "step": step,
                "name": name,
                "goal": goal,
            }),
            Some(Overlay::OrchAddAgent {
                orch_id,
                selected,
                agents,
            }) => json!({
                "kind": "orch_add_agent",
                "orch_id": orch_id,
                "selected": selected,
                "agents": agents,
            }),
            Some(Overlay::OrchRolePicker {
                orch_id,
                agent_id,
                selected,
                custom_mode,
                ..
            }) => json!({
                "kind": "orch_role_picker",
                "orch_id": orch_id,
                "agent_id": agent_id,
                "selected": selected,
                "custom_mode": custom_mode,
            }),
            Some(Overlay::OrchModelPicker {
                orch_id,
                agent_id,
                selected,
                custom_mode,
                ..
            }) => json!({
                "kind": "orch_model_picker",
                "orch_id": orch_id,
                "agent_id": agent_id,
                "selected": selected,
                "custom_mode": custom_mode,
            }),
            Some(Overlay::OrchEffortPicker {
                orch_id,
                agent_id,
                selected,
            }) => json!({
                "kind": "orch_effort_picker",
                "orch_id": orch_id,
                "agent_id": agent_id,
                "selected": selected,
            }),
            Some(Overlay::OrchColorPicker {
                orch_id,
                agent_id,
                selected,
            }) => json!({
                "kind": "orch_color_picker",
                "orch_id": orch_id,
                "agent_id": agent_id,
                "selected": selected,
            }),
            Some(Overlay::OrchEditGoal { orch_id, value, .. }) => json!({
                "kind": "orch_edit_goal",
                "orch_id": orch_id,
                "value": value,
            }),
            Some(Overlay::OrchAddGoal {
                orch_id,
                value,
                edit_index,
                ..
            }) => json!({
                "kind": "orch_add_goal",
                "orch_id": orch_id,
                "value": value,
                "edit_index": edit_index,
            }),
            Some(Overlay::OrchNextGoal { orch_id, selected }) => json!({
                "kind": "orch_next_goal",
                "orch_id": orch_id,
                "selected": selected,
            }),
            Some(Overlay::ConfirmDeleteOrchestration {
                target,
                confirm_input,
                ..
            }) => match target {
                DeleteTarget::Orchestration(orch_id) => json!({
                    "kind": "confirm_delete_orchestration",
                    "orch_id": orch_id,
                    "confirm_input": confirm_input,
                }),
                DeleteTarget::LegacyTask(task_id) => json!({
                    "kind": "confirm_delete_orchestration",
                    "task_id": task_id,
                    "confirm_input": confirm_input,
                }),
                DeleteTarget::Project(project_id) => json!({
                    "kind": "confirm_delete_project",
                    "project_id": project_id,
                    "confirm_input": confirm_input,
                }),
            },
            Some(Overlay::ConfirmDeleteRemote {
                remote_id,
                name,
                selected,
            }) => json!({
                "kind": "confirm_delete_remote",
                "remote_id": remote_id,
                "name": name,
                "selected": if *selected == 0 { "delete" } else { "cancel" },
            }),
            Some(Overlay::ConfirmRemoveAgent {
                orch_id,
                agent_id,
                selected,
            }) => json!({
                "kind": "confirm_remove_agent",
                "orch_id": orch_id,
                "agent_id": agent_id,
                "selected": if *selected == 0 { "remove" } else { "cancel" },
            }),
            Some(Overlay::Plugins { selected }) => json!({
                "kind": "plugins",
                "selected": selected,
            }),
            Some(Overlay::Settings { selected, .. }) => json!({
                "kind": "settings",
                "selected": selected,
                "accent": self.cfg.ui.accent,
            }),
            Some(Overlay::FolderPicker { current_dir, .. }) => json!({
                "kind": "folder_picker",
                "current_dir": current_dir.to_string_lossy(),
            }),
            Some(Overlay::ProjectsList {
                selected, filter, ..
            }) => json!({
                "kind": "projects_list",
                "selected": selected,
                "filter": filter,
            }),
            Some(Overlay::ToolbarScopePicker { selected, .. }) => json!({
                "kind": "toolbar_scope_picker",
                "selected": selected,
            }),
            Some(Overlay::TaskManager { selected }) => json!({
                "kind": "task_manager",
                "selected": selected,
            }),
            Some(Overlay::ToolbarInfo) => json!({
                "kind": "toolbar_info",
            }),
            Some(Overlay::Usage) => json!({
                "kind": "usage",
                "loading": self.usage_loading,
                "agents": self.usage_snapshot.agents.iter().map(|a| json!({
                    "id": a.id,
                    "name": a.name,
                    "plan": a.plan,
                    "source": a.source,
                    "windows": a.windows.iter().map(|w| json!({
                        "label": w.label,
                        "used_percent": w.used_percent,
                        "reset_at": w.reset_at,
                    })).collect::<Vec<_>>(),
                    "error": a.error,
                })).collect::<Vec<_>>(),
            }),
            Some(Overlay::CustomDialog {
                dialog_id,
                values,
                active_field,
                ..
            }) => json!({
                "kind": "custom_dialog",
                "dialog_id": dialog_id,
                "values": values,
                "active_field": active_field,
            }),
            Some(Overlay::ConfirmDialogCommand {
                dialog_title,
                button_label,
                selected,
                ..
            }) => json!({
                "kind": "confirm_dialog_command",
                "dialog_title": dialog_title,
                "button_label": button_label,
                "selected": if *selected == 0 { "run" } else { "cancel" },
            }),
            Some(Overlay::RemoteEditor {
                kind,
                name,
                host,
                port,
                identity_file,
                error,
                ..
            }) => json!({
                "kind": "remote_editor",
                "connection_kind": kind.as_str(),
                "name": name,
                "host": host,
                "port": port,
                "identity_file": identity_file,
                "error": error,
            }),
            Some(Overlay::ToolbarEditor { scope, label, .. }) => json!({
                "kind": "toolbar_editor",
                "scope": scope.as_str(),
                "label": label,
            }),
        }
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "overlay": self.overlay_json(),
            "app": "konsol",
            "version": env!("CARGO_PKG_VERSION"),
            "active_tab": self.tabs.get(self.active).map(|t| t.id.clone()),
            "active_orchestration": self.active_orchestration,
            "active_project": self.active_project,
            "editor": self.editor_json(),
            "projects": self.projects,
            "remotes": self.remotes,
            "custom_dialogs": self.custom_dialogs.values().collect::<Vec<_>>(),
            "global_toolbar": self.global_toolbar,
            "focus": match self.focus { Focus::Left => "left", Focus::Center => "center", Focus::Right => "right" },
            "zoom": self.zoom,
            "prefix_pending": self.prefix,
            "mcp": {
                "url": self.mcp_url,
                "hook_url": self.hook_url_for(None, None),
                "transport": "streamable-http",
                "endpoint_path": "/mcp"
            },
            "config": {
                "default_agent": self.cfg.default_agent,
                "default_runtime": self.cfg.default_runtime.as_str(),
                "default_permission_policy": self.cfg.default_permission_policy.as_str(),
                "auto_mode": self.cfg.auto_mode,
                "auto_verify": self.cfg.auto_verify,
                "persist_state": self.cfg.persist_state,
                "idle_after_ms": self.cfg.idle_after_ms,
                "worktree_root": self.cfg.worktree_root().to_string_lossy(),
                "default_shell": self.cfg.shell(),
            },
            "agents": self.agents_json(),
            "orchestrations": self.orchestrations,
            "tabs": self.tabs_json(),
            "tasks": self.tasks,
            "permissions": self.permissions,
            "worktrees": self.worktrees,
            "messages": self.messages,
            "activity": self.activity,
            "toasts": self.toasts.iter().map(|t| json!({"at": t.at, "message": t.message, "tone": t.tone})).collect::<Vec<_>>(),
            "help": "Use ui_add_widget / ui_update_widget / ui_remove_widget with a tab id and side (left|right) to customize sidebars. Read resource konsol://help for examples.",
        })
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    fn render_frame(&self, frame: &mut Frame) -> UiHits {
        let active_tab = self.tabs.get(self.active);
        let agents_view: Vec<AgentView<'_>> = self
            .cfg
            .agents
            .iter()
            .map(|(name, cfg)| AgentView {
                name: name.as_str(),
                command: if cfg.is_shell_like() {
                    "$SHELL"
                } else {
                    cfg.command.as_str()
                },
            })
            .collect();
        let chips: Vec<TabChip<'_>> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| TabChip {
                id: t.id.as_str(),
                title: t.title.as_str(),
                alive: t.terminal.is_alive(),
                active: self.active_orchestration.is_none()
                    && !self.editor_in_front()
                    && i == self.active,
                attention: self.attention.get(&t.id).map(|a| a.kind.tone()),
            })
            .collect();

        let panel_data = active_tab.map(|tab| PanelData {
            tasks: &self.tasks,
            activity: &self.activity,
            workspace: &tab.workspace_display,
            tab_title: &tab.title,
            terminal_program: &tab.terminal.program_label,
            mcp_url: self.mcp_url.as_deref(),
            agents: &agents_view,
        });
        // Global navigation shown at the top of the left panel: user-opened
        // shells first, then Orchestration workspaces & standalone tasks.
        let (nav_projects, nav_orphan_orchs) = self.build_nav_projects_and_orphans();
        let nav = NavModel {
            shells: self.nav_shells(|project| {
                !project.is_some_and(|id| nav_projects.iter().any(|p| p.project_id == id))
            }),
            projects: nav_projects,
            total_projects: self.projects.len(),
            remotes: self
                .remotes
                .iter()
                .map(|remote| NavRemote {
                    remote_id: remote.id.as_str(),
                    name: remote.name.as_str(),
                    kind: remote.kind,
                })
                .collect(),
            orchestrations: nav_orphan_orchs,
            tasks: self
                .task_tree_order()
                .into_iter()
                .filter(|(ti, _)| self.tasks[*ti].orchestration_id.is_none())
                .map(|(ti, depth)| {
                    let task = &self.tasks[ti];
                    let open_tab = task
                        .tab_id
                        .as_deref()
                        .filter(|tid| self.tabs.iter().any(|t| t.id == *tid));
                    let pending_perms = self
                        .permissions
                        .iter()
                        .filter(|p| {
                            p.task_id.as_deref() == Some(task.id.as_str()) && p.status.is_pending()
                        })
                        .count();
                    NavTask {
                        task_id: task.id.as_str(),
                        title: task.title.as_str(),
                        status: task.status,
                        depth,
                        tab_id: open_tab,
                        active: self.active_orchestration.is_none()
                            && open_tab.is_some_and(|tid| {
                                self.tabs.get(self.active).is_some_and(|t| t.id == tid)
                            }),
                        queued: task.queue.len(),
                        is_acp: task.runtime == RuntimeKind::Acp,
                        pending_perms,
                    }
                })
                .collect(),
        };
        let left = if self.left_collapsed {
            None
        } else {
            active_tab.zip(panel_data).map(|(tab, data)| PanelModel {
                side: Side::Left,
                title: &tab.left.title,
                widgets: &tab.left.widgets,
                data,
                scroll: tab.left.scroll,
                selected: self.panel_selected[0].as_deref(),
                focused: self.focus == Focus::Left,
                nav: Some(nav),
            })
        };
        // Right panel is hidden by default (Activity removed) so terminals get
        // full horizontal width; it only renders when MCP widgets or pending
        // ACP approval widgets are present on the active tab.
        let right = active_tab
            .zip(panel_data)
            .filter(|(tab, _)| !tab.right.widgets.is_empty())
            .map(|(tab, data)| PanelModel {
                side: Side::Right,
                title: &tab.right.title,
                widgets: &tab.right.widgets,
                data,
                scroll: tab.right.scroll,
                selected: self.panel_selected[1].as_deref(),
                focused: self.focus == Focus::Right,
                nav: None,
            });

        let mut orch_cwd_storage = String::new();
        let mut orch_target_storage = String::new();
        let orch_view =
            self.build_active_orchestration_view(&mut orch_cwd_storage, &mut orch_target_storage);
        let mut proj_path_storage = String::new();
        let mut proj_branch_storage: Option<String> = None;
        let proj_view =
            self.build_active_project_view(&mut proj_path_storage, &mut proj_branch_storage);
        let mut status_text = String::new();
        let mut status_tone = Tone::Muted;
        let editor_title = self.editor_title();
        let center = if let Some((status, view)) = self.editor_view() {
            status_text = status;
            status_tone = Tone::Accent;
            Some(CenterModel {
                title: &editor_title,
                program: "Editor",
                handle: None,
                grip: Default::default(),
                transcript: None,
                orchestration: None,
                project: None,
                editor: Some(view),
                error: None,
                focused: self.focus == Focus::Center,
                status_text: &status_text,
                status_tone,
            })
        } else if let Some(orch) = orch_view {
            let active_count = orch.stats.running + orch.stats.waiting;
            status_text = format!("{}/{} active", active_count, orch.stats.total_agents);
            status_tone = if orch.stats.failed > 0 {
                Tone::Danger
            } else if active_count > 0 {
                Tone::Success
            } else {
                Tone::Info
            };
            let title = orch.name;
            Some(CenterModel {
                title,
                program: "Orchestration",
                handle: None,
                grip: Default::default(),
                transcript: None,
                orchestration: Some(orch),
                project: None,
                editor: None,
                error: None,
                focused: self.focus == Focus::Center,
                status_text: &status_text,
                status_tone,
            })
        } else if let Some(proj) = proj_view {
            status_text = format!(
                "{} orch · {} btn",
                proj.orchestrations.len(),
                proj.project_toolbar.len()
            );
            status_tone = Tone::Accent;
            let title = proj.name;
            Some(CenterModel {
                title,
                program: "Project",
                handle: None,
                grip: Default::default(),
                transcript: None,
                orchestration: None,
                project: Some(proj),
                editor: None,
                error: None,
                focused: self.focus == Focus::Center,
                status_text: &status_text,
                status_tone,
            })
        } else {
            if let Some(tab) = active_tab {
                let (text, tone) = if let Some(acp) = &tab.terminal.acp {
                    if acp.is_alive() {
                        if acp.is_busy() {
                            ("acp working".to_string(), Tone::Accent)
                        } else if tab.terminal.acp_session_id.is_some() {
                            ("acp ready".to_string(), Tone::Success)
                        } else {
                            ("acp init".to_string(), Tone::Info)
                        }
                    } else {
                        (
                            format!(
                                "acp exit {}",
                                acp.exit_code()
                                    .map(|c| c.to_string())
                                    .unwrap_or_else(|| "?".into())
                            ),
                            if acp.exit_code() == Some(0) {
                                Tone::Muted
                            } else {
                                Tone::Danger
                            },
                        )
                    }
                } else if let Some(handle) = &tab.terminal.handle {
                    let rt = handle.runtime();
                    if rt.alive {
                        if rt.idle_ms() < SHOWN_BUSY_MS {
                            ("working".to_string(), Tone::Accent)
                        } else {
                            ("ready".to_string(), Tone::Success)
                        }
                    } else {
                        (
                            format!(
                                "exit {}",
                                rt.exit_code
                                    .map(|c| c.to_string())
                                    .unwrap_or_else(|| "?".into())
                            ),
                            if rt.exit_code == Some(0) {
                                Tone::Muted
                            } else {
                                Tone::Danger
                            },
                        )
                    }
                } else {
                    ("starting".to_string(), Tone::Info)
                };
                status_text = if tab.scrollback > 0 {
                    format!("{text} ↑{}", tab.scrollback)
                } else {
                    text
                };
                status_tone = tone;
            }
            active_tab.map(|tab| {
                let transcript = if tab.terminal.is_acp() {
                    let pending_permissions = self
                        .permissions
                        .iter()
                        .filter(|p| p.tab_id == tab.id && p.status.is_pending())
                        .count();
                    Some(AcpTranscriptView {
                        entries: &tab.terminal.transcript,
                        scroll: tab.scrollback,
                        pinned_top: self
                            .acp_view
                            .as_ref()
                            .filter(|(id, width, _, scrollback)| {
                                *id == tab.id
                                    && self.hits.center_inner.is_some_and(|r| r.width == *width)
                                    && *scrollback == tab.scrollback
                                    && (tab.scrollback > 0 || self.selecting_mouse)
                            })
                            .map(|(_, _, top, _)| *top),
                        input: &tab.terminal.acp_input,
                        input_cursor: tab.terminal.acp_input_cursor,
                        pending_permissions,
                        session_id: tab.terminal.acp_session_id.as_deref(),
                    })
                } else {
                    None
                };
                CenterModel {
                    title: &tab.title,
                    program: &tab.terminal.program_label,
                    handle: tab.terminal.handle.as_ref(),
                    grip: konsol_ui::Grip {
                        held: match self.bar_drag {
                            Some(BarDrag::Wheel { row, taken, .. }) => {
                                Some(row.saturating_sub(taken))
                            }
                            _ => None,
                        },
                        up: tab.terminal.wheel.part(),
                    },
                    transcript,
                    orchestration: None,
                    project: None,
                    editor: None,
                    error: None,
                    focused: self.focus == Focus::Center,
                    status_text: &status_text,
                    status_tone,
                }
            })
        };

        // Overlay data must outlive the ScreenModel that borrows it.
        let picker_owned: Vec<(String, String, String, bool)> = match &self.overlay {
            Some(Overlay::AgentPicker { .. }) => self.picker_entries(),
            Some(Overlay::NewThread(state)) => {
                let all = self.picker_entries();
                state
                    .agents
                    .iter()
                    .filter_map(|name| all.iter().find(|(n, ..)| n == name).cloned())
                    .collect()
            }
            Some(Overlay::OrchAddAgent { agents, .. }) => {
                let all = self.picker_entries();
                agents
                    .iter()
                    .filter_map(|name| all.iter().find(|(n, ..)| n == name).cloned())
                    .collect()
            }
            _ => Vec::new(),
        };
        let picker_items: Vec<PickerItem<'_>> = picker_owned
            .iter()
            .map(|(name, cmd, desc, available)| PickerItem {
                name: name.as_str(),
                command: cmd.as_str(),
                description: desc.as_str(),
                available: *available,
            })
            .collect();
        let role_presets_owned = AgentAssignment::built_in_presets();
        let overlay_label_owned: String = match &self.overlay {
            Some(Overlay::Rename {
                target: RenameTarget::Tab(tab_id),
                ..
            }) => self
                .tabs
                .iter()
                .find(|t| t.id == *tab_id)
                .map(|t| t.title.clone())
                .unwrap_or_default(),
            Some(Overlay::Rename {
                target: RenameTarget::Orchestration(orch_id),
                ..
            })
            | Some(Overlay::OrchAddAgent { orch_id, .. })
            | Some(Overlay::OrchAddGoal { orch_id, .. })
            | Some(Overlay::OrchNextGoal { orch_id, .. })
            | Some(Overlay::OrchEditGoal { orch_id, .. }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .map(|o| o.name.clone())
                .unwrap_or_default(),
            Some(Overlay::Rename {
                target: RenameTarget::Project(project_id),
                ..
            }) => self
                .projects
                .iter()
                .find(|p| p.id == *project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default(),
            Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::Orchestration(orch_id),
                ..
            }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .map(|o| o.name.clone())
                .unwrap_or_default(),
            Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::LegacyTask(task_id),
                ..
            }) => self
                .tasks
                .iter()
                .find(|t| t.id == *task_id)
                .map(|t| t.title.clone())
                .unwrap_or_default(),
            Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::Project(project_id),
                ..
            }) => self
                .projects
                .iter()
                .find(|p| p.id == *project_id)
                .map(|p| p.name.clone())
                .unwrap_or_default(),
            Some(Overlay::OrchRolePicker {
                orch_id, agent_id, ..
            })
            | Some(Overlay::OrchModelPicker {
                orch_id, agent_id, ..
            })
            | Some(Overlay::OrchEffortPicker {
                orch_id, agent_id, ..
            })
            | Some(Overlay::OrchColorPicker {
                orch_id, agent_id, ..
            }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .and_then(|o| o.agents.iter().find(|a| a.id == *agent_id))
                .map(|a| a.agent.clone())
                .unwrap_or_else(|| "agent".to_string()),
            Some(Overlay::ConfirmRemoveAgent {
                orch_id, agent_id, ..
            }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .and_then(|o| o.agents.iter().find(|a| a.id == *agent_id))
                .map(|a| a.agent.clone())
                .unwrap_or_else(|| "agent".to_string()),
            _ => String::new(),
        };
        let remove_agent_orch_owned: String = match &self.overlay {
            Some(Overlay::ConfirmRemoveAgent { orch_id, .. }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .map(|o| o.name.clone())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let remove_agent_role_owned: String = match &self.overlay {
            Some(Overlay::ConfirmRemoveAgent {
                orch_id, agent_id, ..
            }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .and_then(|o| o.agents.iter().find(|a| a.id == *agent_id))
                .map(|a| a.assignment.title().to_string())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let plugin_items: Vec<PluginItem<'_>> = self
            .plugins
            .iter()
            .map(|p| PluginItem {
                id: p.id.as_str(),
                name: p.name.as_str(),
                binary: p.binary.as_str(),
                install_cmd: p.install_cmd.as_str(),
                installed: p.installed,
                installing: p.installing,
                status_note: p.status_note.as_deref(),
            })
            .collect();
        let plugins_installed = self.plugins.iter().filter(|p| p.installed).count();
        let plugins_total = self.plugins.len();
        let delete_orch_cwd_owned: String = match &self.overlay {
            Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::Orchestration(orch_id),
                ..
            }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .map(|o| display_path(Path::new(&o.cwd)))
                .unwrap_or_default(),
            Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::LegacyTask(task_id),
                ..
            }) => self
                .tasks
                .iter()
                .find(|t| t.id == *task_id)
                .map(|t| display_path(Path::new(&t.cwd)))
                .unwrap_or_default(),
            Some(Overlay::ConfirmDeleteOrchestration {
                target: DeleteTarget::Project(project_id),
                ..
            }) => self
                .projects
                .iter()
                .find(|p| p.id == *project_id)
                .map(|p| display_path(Path::new(&p.path)))
                .unwrap_or_default(),
            _ => String::new(),
        };
        let settings_cfg_path_owned = crate::config::Config::path()
            .map(|p| display_path(&p))
            .unwrap_or_else(|_| "config.toml".to_string());
        let fp_dir_owned = match &self.overlay {
            Some(Overlay::FolderPicker { current_dir, .. }) => {
                current_dir.to_string_lossy().into_owned()
            }
            _ => String::new(),
        };
        let plist_items_owned: Vec<(String, String, String, usize, usize, bool)> =
            match &self.overlay {
                Some(Overlay::ProjectsList { filter, .. }) => self
                    .filtered_project_indices(filter)
                    .into_iter()
                    .map(|pi| {
                        let p = &self.projects[pi];
                        let orch_count = self
                            .orchestrations
                            .iter()
                            .filter(|o| self.canonical_cached(Path::new(&o.cwd)) == p.path)
                            .count();
                        (
                            p.id.clone(),
                            p.name.clone(),
                            display_path(Path::new(&p.path)),
                            orch_count,
                            p.toolbar.len(),
                            p.hidden,
                        )
                    })
                    .collect(),
                _ => Vec::new(),
            };
        let plist_items: Vec<ProjectListItem<'_>> = plist_items_owned
            .iter()
            .map(|(id, name, path, oc, tc, hidden)| ProjectListItem {
                id: id.as_str(),
                name: name.as_str(),
                path: path.as_str(),
                orch_count: *oc,
                toolbar_count: *tc,
                hidden: *hidden,
            })
            .collect();
        let orch_next_goal_owned: String = match &self.overlay {
            Some(Overlay::OrchNextGoal { orch_id, .. }) => self
                .orchestrations
                .iter()
                .find(|o| o.id == *orch_id)
                .and_then(|o| o.backlog.first().cloned())
                .unwrap_or_default(),
            _ => String::new(),
        };
        let orch_next_summary_owned: String = match &self.overlay {
            Some(Overlay::OrchNextGoal { orch_id, .. }) => self.orchestration_next_summary(orch_id),
            _ => String::new(),
        };
        // Compute agent-started task rows once per draw and reuse them for both
        // the Deployed Tasks overlay and the top-bar count.
        let (spawned_rows_count, mut spawned_rows_for_overlay) = {
            let rows = self.spawned_task_rows();
            (rows.len(), Some(rows))
        };
        let overlay_model = match &self.overlay {
            None => None,
            Some(Overlay::Help) => Some(OverlayModel::Help),
            Some(Overlay::AgentPicker { selected, .. }) => Some(OverlayModel::AgentPicker {
                selected: *selected,
                items: picker_items,
            }),
            Some(Overlay::Rename {
                target,
                value,
                cursor,
            }) => Some(OverlayModel::Rename {
                heading: match target {
                    RenameTarget::Tab(_) => "Rename shell / tab",
                    RenameTarget::Orchestration(_) => "Rename orchestration",
                    RenameTarget::Project(_) => "Rename project",
                },
                current_name: overlay_label_owned.as_str(),
                value: value.as_str(),
                cursor: *cursor,
            }),
            Some(Overlay::McpInfo) => Some(OverlayModel::McpInfo {
                url: self.mcp_url.as_deref(),
                lines: Vec::new(),
            }),
            Some(Overlay::Palette(p)) => Some(OverlayModel::Palette(p.view())),
            Some(Overlay::Color(p)) => {
                Some(OverlayModel::Color(p.view(&self.cfg.ui.custom_colors)))
            }
            Some(Overlay::Form(f)) => Some(OverlayModel::Form(f.view())),
            Some(Overlay::Update { selected, .. }) => {
                Some(OverlayModel::Update(self.update_view(*selected)))
            }
            Some(Overlay::ConfirmQuit { selected, reopen }) => {
                let running_processes = self.tabs.iter().filter(|t| t.terminal.is_alive()).count();
                Some(OverlayModel::ConfirmQuit {
                    selected: *selected,
                    reopen: *reopen,
                    open_tabs: self.tabs.len(),
                    running_processes,
                })
            }
            Some(Overlay::NewOrchestration {
                step,
                name,
                name_cursor,
                goal,
                goal_cursor,
                error,
            }) => Some(OverlayModel::NewOrchestration {
                step: *step,
                name: name.as_str(),
                name_cursor: *name_cursor,
                goal: goal.as_str(),
                goal_cursor: *goal_cursor,
                error: error.as_deref(),
            }),
            Some(Overlay::OrchAddAgent { selected, .. }) => Some(OverlayModel::OrchAddAgent {
                orch_name: overlay_label_owned.as_str(),
                selected: *selected,
                items: picker_items,
            }),
            Some(Overlay::OrchRolePicker {
                selected,
                custom_mode,
                custom_field,
                custom_title,
                custom_title_cursor,
                custom_instructions,
                custom_instructions_cursor,
                error,
                ..
            }) => {
                let items: Vec<(&str, &str, Tone)> = role_presets_owned
                    .iter()
                    .map(|p| (p.title(), p.short_description(), p.tone()))
                    .collect();
                Some(OverlayModel::OrchRolePicker {
                    agent_label: overlay_label_owned.as_str(),
                    selected: *selected,
                    items,
                    custom_mode: *custom_mode,
                    custom_field: *custom_field,
                    custom_title: custom_title.as_str(),
                    custom_title_cursor: *custom_title_cursor,
                    custom_instructions: custom_instructions.as_str(),
                    custom_instructions_cursor: *custom_instructions_cursor,
                    error: error.as_deref(),
                })
            }
            Some(Overlay::OrchModelPicker {
                selected,
                models,
                filter,
                filter_cursor,
                source,
                loading,
                custom_mode,
                custom_value,
                custom_value_cursor,
                ..
            }) => Some(OverlayModel::OrchModelPicker {
                agent_label: overlay_label_owned.as_str(),
                selected: *selected,
                models: filter_model_list(models, filter),
                filter: filter.as_str(),
                filter_cursor: *filter_cursor,
                source: source.as_str(),
                loading: *loading,
                custom_mode: *custom_mode,
                custom_value: custom_value.as_str(),
                custom_value_cursor: *custom_value_cursor,
            }),
            Some(Overlay::OrchEffortPicker { selected, .. }) => {
                Some(OverlayModel::OrchEffortPicker {
                    agent_label: overlay_label_owned.as_str(),
                    selected: *selected,
                })
            }
            Some(Overlay::OrchColorPicker { selected, .. }) => {
                Some(OverlayModel::OrchColorPicker {
                    agent_label: overlay_label_owned.as_str(),
                    selected: *selected,
                })
            }
            Some(Overlay::OrchEditGoal { value, cursor, .. }) => Some(OverlayModel::OrchEditGoal {
                orch_name: overlay_label_owned.as_str(),
                value: value.as_str(),
                cursor: *cursor,
            }),
            Some(Overlay::OrchAddGoal {
                value,
                cursor,
                edit_index,
                ..
            }) => Some(OverlayModel::OrchAddGoal {
                orch_name: overlay_label_owned.as_str(),
                value: value.as_str(),
                cursor: *cursor,
                is_edit: edit_index.is_some(),
            }),
            Some(Overlay::OrchNextGoal {
                orch_id, selected, ..
            }) => Some(OverlayModel::OrchNextGoal {
                orch_name: overlay_label_owned.as_str(),
                goal: orch_next_goal_owned.as_str(),
                summary: orch_next_summary_owned.as_str(),
                backlog_len: self
                    .orchestrations
                    .iter()
                    .find(|o| o.id == *orch_id)
                    .map(|o| o.backlog.len())
                    .unwrap_or(0),
                selected: *selected,
            }),
            Some(Overlay::ConfirmDeleteOrchestration {
                target,
                confirm_input,
                confirm_input_cursor,
                error,
            }) => {
                let (agent_count, running_count, is_legacy_task, is_project) = match target {
                    DeleteTarget::Orchestration(orch_id) => {
                        let (ac, rc) = self
                            .orchestrations
                            .iter()
                            .find(|o| o.id == *orch_id)
                            .map(|o| {
                                let running = o
                                    .agents
                                    .iter()
                                    .filter(|a| {
                                        a.tab_id.as_deref().is_some_and(|tid| {
                                            self.tabs
                                                .iter()
                                                .any(|t| t.id == tid && t.terminal.is_alive())
                                        })
                                    })
                                    .count();
                                (o.agents.len(), running)
                            })
                            .unwrap_or((0, 0));
                        (ac, rc, false, false)
                    }
                    DeleteTarget::LegacyTask(_) => (0, 0, true, false),
                    DeleteTarget::Project(_) => (0, 0, false, true),
                };
                Some(OverlayModel::ConfirmDeleteOrchestration {
                    orch_name: overlay_label_owned.as_str(),
                    cwd: delete_orch_cwd_owned.as_str(),
                    agent_count,
                    running_count,
                    is_legacy_task,
                    is_project,
                    confirm_input: confirm_input.as_str(),
                    confirm_input_cursor: *confirm_input_cursor,
                    error: error.as_deref(),
                })
            }
            Some(Overlay::ConfirmRemoveAgent { selected, .. }) => {
                Some(OverlayModel::ConfirmRemoveAgent {
                    orch_name: remove_agent_orch_owned.as_str(),
                    agent_label: overlay_label_owned.as_str(),
                    role_title: remove_agent_role_owned.as_str(),
                    selected: *selected,
                })
            }
            Some(Overlay::ConfirmDeleteRemote { name, selected, .. }) => {
                Some(OverlayModel::ConfirmDeleteRemote {
                    name: name.as_str(),
                    selected: *selected,
                })
            }
            Some(Overlay::Plugins { selected }) => Some(OverlayModel::Plugins {
                selected: *selected,
                items: plugin_items,
            }),
            Some(Overlay::Settings {
                selected,
                mcp_port_input,
                mcp_port_cursor,
                editing_port,
                error,
            }) => Some(OverlayModel::Settings(Box::new(settings::SettingsView {
                version: env!("CARGO_PKG_VERSION"),
                config_path: settings_cfg_path_owned.as_str(),
                accent: self.cfg.ui.accent.as_str(),
                nav_color: self.cfg.ui.nav_color.as_str(),
                bg_color: self.cfg.ui.bg_color.as_str(),
                terminal_colors: self.cfg.ui.colors.as_str(),
                mcp_enabled: self.cfg.mcp.enabled,
                mcp_host: self.cfg.mcp.host.as_str(),
                mcp_port_input: mcp_port_input.as_str(),
                mcp_port_cursor: *mcp_port_cursor,
                editing_port: *editing_port,
                mcp_active_url: self.mcp_url.as_deref(),
                auto_mode: self.cfg.auto_mode,
                show_system_stats: self.cfg.ui.show_system_stats,
                show_usage_button: self.cfg.ui.show_usage_button,
                switches: Feature::ALL
                    .iter()
                    .map(|f| settings::Switch {
                        label: f.label(),
                        page: f.page(),
                        on: self.cfg.features.get(*f),
                        text: [f.describe(true), f.describe(false)],
                    })
                    .collect(),
                selected: *selected,
                plugins_installed,
                plugins_total,
                error: error.as_deref(),
            }))),
            Some(Overlay::FolderPicker {
                entries,
                selected,
                show_hidden,
                creating_folder,
                new_folder_name,
                new_folder_name_cursor,
                path_input,
                path_cursor,
                editing_path,
                error,
                ..
            }) => Some(OverlayModel::FolderPicker {
                current_dir: fp_dir_owned.as_str(),
                entries: entries
                    .iter()
                    .map(|e| FolderEntryView {
                        name: e.name.as_str(),
                        is_parent: e.is_parent,
                    })
                    .collect(),
                selected: *selected,
                show_hidden: *show_hidden,
                creating_folder: *creating_folder,
                new_folder_name: new_folder_name.as_str(),
                new_folder_name_cursor: *new_folder_name_cursor,
                path_input: path_input.as_str(),
                path_cursor: *path_cursor,
                editing_path: *editing_path,
                error: error.as_deref(),
            }),
            Some(Overlay::ProjectsList {
                selected,
                filter,
                filter_cursor,
            }) => Some(OverlayModel::ProjectsList {
                items: plist_items,
                selected: *selected,
                filter: filter.as_str(),
                filter_cursor: *filter_cursor,
            }),
            Some(Overlay::ToolbarScopePicker { selected, items }) => {
                Some(OverlayModel::ToolbarScopePicker {
                    selected: *selected,
                    items: items
                        .iter()
                        .map(|item| ToolbarScopeOption {
                            label: item.label.clone(),
                            detail: item.detail.clone(),
                            active: item.active,
                        })
                        .collect(),
                })
            }
            Some(Overlay::TaskManager { selected }) => {
                let rows = self.task_manager_rows();
                let spawned = spawned_rows_for_overlay.take().unwrap_or_default();
                let total = rows.len() + spawned.len();
                let selected = (*selected).min(total.saturating_sub(1));
                Some(OverlayModel::TaskManager(
                    konsol_ui::model::TaskManagerView {
                        rows,
                        spawned,
                        selected,
                        stats_line: crate::sysmon::format_stats_line(&self.sys_stats),
                    },
                ))
            }
            Some(Overlay::ToolbarInfo) => Some(OverlayModel::ToolbarInfo),
            Some(Overlay::Usage) => {
                let agents = self
                    .usage_snapshot
                    .agents
                    .iter()
                    .map(|a| {
                        let mut subtitle_parts = Vec::new();
                        if let Some(plan) = a.plan.as_deref().filter(|p| !p.trim().is_empty()) {
                            subtitle_parts.push(plan.to_string());
                        }
                        if !a.source.trim().is_empty() {
                            subtitle_parts.push(a.source.clone());
                        }
                        konsol_ui::model::UsageAgentView {
                            name: a.name.clone(),
                            subtitle: subtitle_parts.join(" · "),
                            windows: a
                                .windows
                                .iter()
                                .map(|w| konsol_ui::model::UsageWindowView {
                                    label: w.label.clone(),
                                    percent: w.used_percent,
                                    reset: usage::reset_label(w.reset_at),
                                    detail: w.detail.clone(),
                                })
                                .collect(),
                            notes: a.notes.clone(),
                            error: a.error.clone(),
                            updated: a.updated_at.clone(),
                        }
                    })
                    .collect();
                Some(OverlayModel::Usage(konsol_ui::model::UsageView {
                    agents,
                    loading: self.usage_loading,
                    updated_at: self.usage_snapshot.updated_at.clone(),
                }))
            }
            Some(Overlay::CustomDialog {
                dialog_id,
                values,
                cursors,
                active_field,
                error,
                ..
            }) => {
                let dialog = self.custom_dialogs.get(dialog_id);
                let title = match dialog {
                    Some(d) => match d.creator_task_id.as_deref() {
                        Some(owner) => format!("Agent Dialog · {owner} — {}", d.title),
                        None => d.title.clone(),
                    },
                    None => "Custom Dialog".to_string(),
                };
                let body = dialog.map(|d| d.body.clone()).unwrap_or_default();
                let fields: Vec<konsol_ui::model::DialogFieldView> = dialog
                    .map(|d| {
                        d.fields
                            .iter()
                            .enumerate()
                            .map(|(i, f)| konsol_ui::model::DialogFieldView {
                                label: f.label.clone(),
                                value: values.get(i).cloned().unwrap_or_default(),
                                placeholder: f.placeholder.clone().unwrap_or_default(),
                                cursor: cursors.get(i).copied().unwrap_or(0),
                                focused: i == *active_field,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let first_button = fields.len();
                let buttons: Vec<konsol_ui::model::DialogButtonView> = dialog
                    .map(|d| {
                        d.buttons
                            .iter()
                            .enumerate()
                            .map(|(i, b)| konsol_ui::model::DialogButtonView {
                                label: b.label.clone(),
                                tone: b.tone.unwrap_or(Tone::Accent),
                                focused: first_button + i == *active_field,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let preview = dialog.and_then(|d| {
                    if *active_field >= d.fields.len() {
                        let bi = *active_field - d.fields.len();
                        d.buttons.get(bi).map(|b| {
                            let action = substitute_dialog_action(&b.action, d, values);
                            format_action_preview(&action)
                        })
                    } else {
                        None
                    }
                });
                let (action_preview, action_preview_critical) = match preview {
                    Some((text, critical)) => (Some(text), critical),
                    None => (None, false),
                };
                Some(OverlayModel::CustomDialog {
                    title,
                    body,
                    fields,
                    buttons,
                    action_preview,
                    action_preview_critical,
                    error: error.as_deref(),
                })
            }
            Some(Overlay::ConfirmDialogCommand {
                dialog_title,
                button_label,
                action,
                selected,
                ..
            }) => {
                let (preview, _) = format_action_preview(action);
                Some(OverlayModel::ConfirmDialogCommand {
                    dialog_title: dialog_title.as_str(),
                    button_label: button_label.as_str(),
                    preview,
                    selected: *selected,
                })
            }
            Some(Overlay::RemoteEditor {
                editing_id,
                kind,
                name,
                name_cursor,
                host,
                host_cursor,
                user,
                user_cursor,
                port,
                port_cursor,
                identity_file,
                identity_file_cursor,
                active_field,
                error,
            }) => Some(OverlayModel::RemoteEditor {
                is_edit: editing_id.is_some(),
                kind: *kind,
                name: name.as_str(),
                name_cursor: *name_cursor,
                host: host.as_str(),
                host_cursor: *host_cursor,
                user: user.as_str(),
                user_cursor: *user_cursor,
                port: port.as_str(),
                port_cursor: *port_cursor,
                identity_file: identity_file.as_str(),
                identity_file_cursor: *identity_file_cursor,
                active_field: *active_field,
                error: error.as_deref(),
            }),
            Some(Overlay::ToolbarEditor {
                editing_id,
                original_action: _,
                scope,
                label,
                label_cursor,
                icon_input,
                icon_input_cursor,
                command,
                command_cursor,
                tone,
                icon_only,
                active_field,
                error,
            }) => Some(OverlayModel::ToolbarEditor {
                is_edit: editing_id.is_some(),
                scope: *scope,
                label: label.as_str(),
                label_cursor: *label_cursor,
                icon_input: icon_input.as_str(),
                icon_input_cursor: *icon_input_cursor,
                command: command.as_str(),
                command_cursor: *command_cursor,
                tone: *tone,
                icon_only: *icon_only,
                active_field: *active_field,
                error: error.as_deref(),
            }),
            Some(Overlay::NewThread(state)) => {
                let step = match state.step {
                    NewThreadStep::Name => DialogStep::Name,
                    NewThreadStep::Agent => DialogStep::Agent,
                    NewThreadStep::Prompt => DialogStep::Prompt,
                };
                let agent = state
                    .agents
                    .get(state.agent_idx)
                    .map(String::as_str)
                    .unwrap_or("");
                Some(OverlayModel::NewThread(NewThreadModel {
                    step,
                    name: &state.name,
                    name_cursor: state.name_cursor,
                    prompt: &state.prompt,
                    prompt_cursor: state.prompt_cursor,
                    agent,
                    selected_agent: state.agent_idx,
                    items: picker_items,
                    worktree: state.worktree,
                    worktree_enabled: state.worktree_enabled,
                    error: state.error.as_deref(),
                }))
            }
        };

        let hint: &str = if self.prefix {
            "c new tab · o new agent · x close · r rename · h/l focus · z zoom · ? help · m mcp · q quit"
        } else {
            match &self.overlay {
                Some(Overlay::AgentPicker { .. }) => "↑↓ choose · Enter open · Esc cancel",
                Some(Overlay::Rename { .. }) => "Type a new name · Enter save · Esc cancel",
                Some(Overlay::NewOrchestration { step, .. }) => {
                    if *step == 0 {
                        "Type orchestration name · Enter next · Esc cancel"
                    } else {
                        "Type optional goal · Enter create workspace · Esc back"
                    }
                }
                Some(Overlay::OrchAddAgent { .. }) => {
                    "↑↓ choose agent · Enter add to orchestration · Esc cancel"
                }
                Some(Overlay::OrchRolePicker { custom_mode, .. }) => {
                    if *custom_mode {
                        "Tab switch Title / Instructions · Enter save · Esc back"
                    } else {
                        "↑↓ choose Task & Role (or + Custom...) · Enter select · Esc cancel"
                    }
                }
                Some(Overlay::OrchModelPicker { custom_mode, .. }) => {
                    if *custom_mode {
                        "Type custom model ID · Enter save · Esc back"
                    } else {
                        "Type to filter · ↑↓ choose · Ctrl+R refresh live models · Enter select · Esc cancel"
                    }
                }
                Some(Overlay::OrchEffortPicker { .. }) => {
                    "↑↓ choose effort level · Enter select · Esc cancel"
                }
                Some(Overlay::OrchColorPicker { .. }) => {
                    "↑↓/scroll choose agent color · Enter select · Esc cancel"
                }
                Some(Overlay::OrchEditGoal { .. }) => "Type goal · Enter save · Esc cancel",
                Some(Overlay::OrchAddGoal { .. }) => {
                    "Type next goal · Enter add to backlog · Esc cancel"
                }
                Some(Overlay::OrchNextGoal { .. }) => {
                    "↑↓ choose Fresh+Summary or Keep Lead · Enter start · Esc cancel"
                }
                Some(Overlay::ConfirmDeleteOrchestration { .. }) => {
                    "Type 'delete' then press Enter to confirm · Esc cancel (folder is NOT deleted)"
                }
                Some(Overlay::ConfirmRemoveAgent { .. }) => {
                    "←→ / Tab choose Remove or Cancel · Enter confirm · y/n · Esc cancel"
                }
                Some(Overlay::ConfirmDeleteRemote { .. }) => {
                    "←→ / Tab choose Delete or Cancel · Enter confirm · y/n · Esc cancel"
                }
                Some(Overlay::Plugins { .. }) => {
                    "↑↓ choose adapter · Enter / click Install · r refresh · Esc close"
                }
                Some(Overlay::Settings { .. }) => {
                    "↑↓ choose · ←→ or Tab other page · Enter/Space change · Esc close"
                }
                Some(Overlay::FolderPicker { .. }) => {
                    "↑↓ select · Enter/→ open · ← back · click Choose (or c) · n New Folder · Esc"
                }
                Some(Overlay::ProjectsList { .. }) => {
                    "Type to filter · ↑↓ select · Enter open project · Esc close"
                }
                Some(Overlay::ToolbarScopePicker { .. }) => {
                    "↑↓ choose scope · Enter switch General/project · Esc cancel"
                }
                Some(Overlay::TaskManager { .. }) => {
                    "↑↓ select · Enter open tab · x/Delete stop & close · r refresh stats · Esc close"
                }
                Some(Overlay::ToolbarInfo) => "Esc close",
                Some(Overlay::Usage) => "↑↓/scroll · r refresh usage · Esc close",
                Some(Overlay::CustomDialog { .. }) => {
                    "Tab switch field/button · type edit · Enter run · Esc close"
                }
                Some(Overlay::ConfirmDialogCommand { .. }) => {
                    "←→ / Tab choose Run once or Cancel · Enter confirm · y/n · Esc cancel"
                }
                Some(Overlay::RemoteEditor { .. }) => {
                    "Tab/Up/Down switch field · Space toggle SSH/SFTP · Enter save · Esc cancel"
                }
                Some(Overlay::ToolbarEditor { .. }) => {
                    "Tab switch field · Ctrl+←→ icon · Space toggle Scope/Tone · Enter save · Esc cancel"
                }
                Some(Overlay::NewThread(state)) => match state.step {
                    NewThreadStep::Name => "Type a name · Enter next · Esc cancel",
                    NewThreadStep::Agent => "↑↓ choose an agent · Enter next · Esc back",
                    NewThreadStep::Prompt => {
                        if state.worktree_enabled {
                            "Type a prompt (optional) · Enter start · Tab toggle worktree · Esc back"
                        } else {
                            "Type a prompt (optional) · Enter start · Esc back"
                        }
                    }
                },
                Some(Overlay::Help) | Some(Overlay::McpInfo) => "Esc close",
                Some(Overlay::Palette(p)) if p.searchable => {
                    "Type to search · ↑↓ choose · Enter open · Esc close"
                }
                Some(Overlay::Palette(_)) => "↑↓ choose · Enter open · Esc close",
                Some(Overlay::Color(_)) => {
                    "Type a hex value or use arrows / mouse · Tab next · Enter use · Esc cancel"
                }
                Some(Overlay::Update { .. }) => "←→ choose · Enter use · Esc close",
                Some(Overlay::Form(_)) => "↑↓/Tab field · Enter next · Esc cancel",
                Some(Overlay::ConfirmQuit { .. }) if self.editor.unsaved() > 0 => {
                    "Files that are not saved open again with their changes at the next start"
                }
                Some(Overlay::ConfirmQuit { .. }) => {
                    "←→ / Tab choose OK or Cancel · Enter confirm · Esc cancel"
                }
                None => match self.focus {
                    Focus::Center if self.active_orchestration.is_some() => {
                        let in_comms = self
                            .active_orchestration
                            .as_deref()
                            .and_then(|id| self.orch_tab.get(id).copied())
                            == Some(OrchestrationTab::Comms);
                        if in_comms {
                            "i compose · Shift+Tab Lead/All · Tab agent · Enter send live · ↑↓ scroll · 1/Esc Overview · Ctrl+Esc quit"
                        } else {
                            "↑↓ agent · ←→/Tab field · Enter edit/open · n rename · a add · s/S start/stop · C Comms · Ctrl+Esc quit"
                        }
                    }
                    Focus::Center => {
                        "Click tabs · Right-click rename · × closes · Ctrl+B menu · Ctrl+Esc / Ctrl+Q quit"
                    }
                    Focus::Left | Focus::Right => {
                        "↑↓ select · Enter open · Tab focus · Ctrl+B menu · Ctrl+Esc / Ctrl+Q quit"
                    }
                },
            }
        };

        let special_hint = self.find_hint().or_else(|| {
            if self.editor_in_front() {
                return self.editor_hint().map(str::to_string);
            }
            let waiting = self.waiting_here();
            (waiting > 0 && self.focus == Focus::Center && self.active_orchestration.is_none())
                .then(|| format!("{waiting} prompt(s) wait for this agent · Ctrl+B i show"))
        });
        let hint = match &special_hint {
            Some(text) if self.overlay.is_none() && !self.prefix => text,
            _ => hint,
        };
        let mut right_status = if self.cfg.ui.show_system_stats {
            crate::sysmon::format_stats_line(&self.sys_stats)
        } else {
            String::new()
        };
        if self.awake.is_held() {
            let gap = if right_status.is_empty() { "" } else { " · " };
            right_status = format!("awake{gap}{right_status}");
        }
        let deployed_tasks = self
            .tasks
            .iter()
            .filter(|t| !t.status.is_terminal())
            .count()
            + spawned_rows_count;
        let toast = self.toasts.last().map(|t| (t.message.as_str(), t.tone));

        let update = self.update_mark();
        let toolbar = self.build_toolbar_view();
        let model = ScreenModel {
            theme: &self.theme,
            brand: "konsol",
            update: update.as_deref(),
            tabs: chips,
            active_tab: self.active,
            toolbar,
            left,
            right,
            center,
            focus: self.focus,
            prefix: self.prefix,
            zoom: self.zoom,
            left_collapsed: self.left_collapsed,
            hint,
            right_status: &right_status,
            toast,
            overlay: overlay_model,
            overlay_scroll: self.overlay_scroll,
            overlay_follow_focus: self.overlay_follow_focus,
            left_width: self.left_width,
            right_width: self.right_width,
            selection: self.selection,
            plugins_installed,
            plugins_total,
            deployed_tasks,
        };
        konsol_ui::draw(frame, &model)
    }

    fn apply_hits(&mut self, hits: UiHits) {
        if let Some(cr) = hits.center_rect {
            self.last_center_size = (
                cr.height.saturating_sub(2).max(10),
                cr.width.saturating_sub(2).max(20),
            );
        }
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.left.scroll = hits.applied_scroll[0];
            tab.right.scroll = hits.applied_scroll[1];
        }
        let active_pseudo = if let Some(orch_id) = &self.active_orchestration {
            Some(format!("@orch:{orch_id}"))
        } else {
            self.tabs
                .get(self.active)
                .map(|tab| format!("@tab:{}", tab.id))
        };
        let selected_before = self.panel_selected.clone();
        for side in 0..2 {
            let order = &hits.action_order[side];
            let still_valid = self.panel_selected[side]
                .as_ref()
                .is_some_and(|id| order.contains(id));
            if !still_valid {
                // Prefer the entry of the active tab in the left navigation.
                let preferred = if side == 0 {
                    active_pseudo
                        .as_ref()
                        .and_then(|pseudo| order.iter().find(|id| *id == pseudo).cloned())
                } else {
                    None
                };
                self.panel_selected[side] = preferred.or_else(|| order.first().cloned());
            }
        }
        if self.panel_selected != selected_before {
            // The frame just drawn does not highlight the new selection yet.
            self.needs_draw = true;
        }
        let mut hits = hits;
        if hits.left_toggle.is_none() {
            hits.left_toggle = hits.action_rects[0]
                .iter()
                .find(|(_, id)| id == "@nav:toggle")
                .map(|(rect, _)| *rect);
        }
        let resized =
            hits.editor_text.map(|r| r.as_size()) != self.hits.editor_text.map(|r| r.as_size());
        self.hits = hits;
        if resized && self.editor_in_front() {
            self.editor_resized();
        }
        self.sync_center_scroll();
        if self.selecting_mouse {
            self.capture_selected_rows();
            if self.update_selection_end() {
                self.needs_draw = true;
            }
        }
    }

    /// Bring stored scroll offsets in line with what was actually rendered, so
    /// scrolling past an end never has to be undone row by row.
    fn sync_center_scroll(&mut self) {
        self.acp_view = None;
        let Some(area) = self.hits.center_scroll else {
            return;
        };
        if let Some(id) = &self.active_orchestration {
            if let Some(scroll) = self.orch_scroll.get_mut(id) {
                *scroll = (*scroll).min(area.max_top);
            }
        } else if let Some(id) = &self.active_project {
            if let Some(scroll) = self.project_scroll.get_mut(id) {
                *scroll = (*scroll).min(area.max_top);
            }
        } else if let Some(tab) = self.tabs.get_mut(self.active)
            && tab.terminal.is_acp()
        {
            tab.scrollback = area.max_top - area.top;
            self.acp_view = Some((tab.id.clone(), area.rect.width, area.top, tab.scrollback));
        }
    }

    pub fn draw<B: Backend>(&mut self, terminal: &mut Terminal<B>) -> anyhow::Result<()>
    where
        B::Error: Send + Sync + 'static,
    {
        if self.overlay.is_none() {
            self.overlay_scroll = 0;
        }
        if self.selection.is_some() && self.selection_view != self.center_view_key() {
            self.clear_selection();
        }
        self.update_find();
        self.prepare_editor();
        self.preview_color();
        self.background_dirty = false;
        self.shown_busy = self.active_terminal_busy();
        // Before the screens are read, so output during the frame is announced.
        for handle in self.tabs.iter().filter_map(|t| t.terminal.handle.as_ref()) {
            handle.expect_output();
        }
        let mut captured: Option<UiHits> = None;
        terminal.draw(|frame| {
            let hits = self.render_frame(frame);
            if self.overlay.is_none() {
                self.paint_find(frame, &hits);
            }
            let console = self.depth == konsol_ui::depth::ColorDepth::Sixteen
                && std::env::var("TERM").is_ok_and(|t| t == "linux");
            konsol_ui::depth::fit_frame(frame.buffer_mut(), self.depth, console, &self.theme);
            captured = Some(hits);
        })?;
        if let Some(hits) = captured {
            self.apply_hits(hits);
        }
        Ok(())
    }
}

fn substitute_dialog_text(text: &str, dialog: &CustomDialog, values: &[String]) -> String {
    let mut out = text.to_string();
    for (i, field) in dialog.fields.iter().enumerate() {
        let val = values.get(i).map(String::as_str).unwrap_or("");
        out = out.replace(&format!("{{{{{}}}}}", field.id), val);
    }
    out
}

/// True when a dialog action carries a shell command/text that must not run
/// without explicit user confirmation. Covers RunCommand, OpenTab command and
/// TerminalInput text (including values injected via `{{field}}` substitution).
fn action_critical_command(action: &ActionSpec) -> bool {
    match action {
        ActionSpec::RunCommand { command, .. } => {
            permission_command_is_critical(Some(command.as_str()))
        }
        ActionSpec::OpenTab {
            command: Some(command),
            ..
        } => permission_command_is_critical(Some(command.as_str())),
        ActionSpec::TerminalInput { text, .. } => {
            permission_command_is_critical(Some(text.as_str()))
        }
        _ => false,
    }
}

/// Human-readable preview + `critical` flag for a (substituted) dialog action.
fn format_action_preview(action: &ActionSpec) -> (String, bool) {
    match action {
        ActionSpec::RunCommand {
            command,
            cwd,
            title,
            ..
        } => {
            let mut text = format!("Run command '{title}': {command}");
            if let Some(cwd) = cwd {
                text.push_str(&format!("  (cwd: {cwd})"));
            }
            (text, action_critical_command(action))
        }
        ActionSpec::AgentTask {
            title,
            prompt,
            agent,
            ..
        } => (
            format!(
                "Start agent task '{title}'{}: {}",
                agent
                    .as_deref()
                    .map(|a| format!(" ({a})"))
                    .unwrap_or_default(),
                clamp_text(prompt, 200)
            ),
            false,
        ),
        ActionSpec::OpenTab {
            title,
            agent,
            command,
            cwd,
        } => (
            format!(
                "Open tab '{}'{}: {}",
                title.as_deref().unwrap_or("tab"),
                agent
                    .as_deref()
                    .map(|a| format!(" ({a})"))
                    .unwrap_or_default(),
                command
                    .as_deref()
                    .or(cwd.as_deref())
                    .unwrap_or("default shell")
            ),
            action_critical_command(action),
        ),
        ActionSpec::TerminalInput { text, submit } => (
            format!(
                "Type into terminal{}: {}",
                if *submit { " and submit" } else { "" },
                clamp_text(text, 200)
            ),
            action_critical_command(action),
        ),
        ActionSpec::Notify { message, .. } => {
            (format!("Notify: {}", clamp_text(message, 200)), false)
        }
        ActionSpec::SelectTab { tab } => (format!("Select tab: {tab}"), false),
        ActionSpec::OpenDialog { dialog_id } => (format!("Open dialog: {dialog_id}"), false),
        ActionSpec::PermissionRespond { .. } => (
            "Permission approval is not allowed for custom dialog buttons".to_string(),
            true,
        ),
    }
}

fn substitute_dialog_action(
    action: &ActionSpec,
    dialog: &CustomDialog,
    values: &[String],
) -> ActionSpec {
    let s = |v: &str| substitute_dialog_text(v, dialog, values);
    match action {
        ActionSpec::TerminalInput { text, submit } => ActionSpec::TerminalInput {
            text: s(text),
            submit: *submit,
        },
        ActionSpec::OpenTab {
            title,
            agent,
            command,
            cwd,
        } => ActionSpec::OpenTab {
            title: title.as_deref().map(s),
            agent: agent.clone(),
            command: command.as_deref().map(s),
            cwd: cwd.as_deref().map(s),
        },
        ActionSpec::RunCommand {
            title,
            command,
            cwd,
            worktree,
            activate,
        } => ActionSpec::RunCommand {
            title: s(title),
            command: s(command),
            cwd: cwd.as_deref().map(s),
            worktree: *worktree,
            activate: *activate,
        },
        ActionSpec::AgentTask {
            title,
            prompt,
            agent,
            cwd,
            worktree,
            base,
            activate,
        } => ActionSpec::AgentTask {
            title: s(title),
            prompt: s(prompt),
            agent: agent.clone(),
            cwd: cwd.as_deref().map(s),
            worktree: *worktree,
            base: base.clone(),
            activate: *activate,
        },
        ActionSpec::Notify { message, level } => ActionSpec::Notify {
            message: s(message),
            level: *level,
        },
        ActionSpec::SelectTab { tab } => ActionSpec::SelectTab { tab: s(tab) },
        ActionSpec::PermissionRespond {
            request_id,
            decision,
        } => ActionSpec::PermissionRespond {
            request_id: s(request_id),
            decision: *decision,
        },
        ActionSpec::OpenDialog { dialog_id } => ActionSpec::OpenDialog {
            dialog_id: s(dialog_id),
        },
    }
}

/// Check whether a requested path stays inside the task's worktree/workspace
/// and satisfies its TaskScope readonly/writable patterns.
pub(crate) fn permission_path_in_bounds(
    worktree_root: &Path,
    raw_path: &str,
    scope: Option<&konsol_core::TaskScope>,
) -> bool {
    let Ok(resolved) = konsol_acp::resolve_scoped_path(worktree_root, raw_path) else {
        return false;
    };
    let root = worktree_root
        .canonicalize()
        .unwrap_or_else(|_| worktree_root.to_path_buf());
    let rel = resolved
        .strip_prefix(&root)
        .unwrap_or(&resolved)
        .to_string_lossy()
        .replace('\\', "/");
    if let Some(sc) = scope {
        if !sc.readonly.is_empty()
            && sc
                .readonly
                .iter()
                .any(|ro| konsol_acp::scope_pattern_matches(ro, &rel))
        {
            return false;
        }
        if !sc.writable.is_empty()
            && !sc
                .writable
                .iter()
                .any(|w| konsol_acp::scope_pattern_matches(w, &rel))
        {
            return false;
        }
    }
    true
}

#[derive(Clone)]
struct ShellToken {
    text: String,
    quoted: bool,
}

/// Quote-aware shell-ish tokenizer preserving separators as standalone tokens.
fn shell_command_tokens(cmd: &str) -> Vec<ShellToken> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quoted_token = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let flush = |tokens: &mut Vec<ShellToken>, cur: &mut String, quoted_token: &mut bool| {
        if !cur.is_empty() || *quoted_token {
            tokens.push(ShellToken {
                text: std::mem::take(cur),
                quoted: *quoted_token,
            });
            *quoted_token = false;
        }
    };
    for ch in cmd.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            quoted_token = true;
            continue;
        }
        if ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')' | '`' | '\n') {
            flush(&mut tokens, &mut cur, &mut quoted_token);
            if !ch.is_whitespace() {
                tokens.push(ShellToken {
                    text: ch.to_string(),
                    quoted: false,
                });
            }
            continue;
        }
        cur.push(ch);
    }
    flush(&mut tokens, &mut cur, &mut quoted_token);
    tokens
}

fn is_env_assignment(token: &ShellToken) -> bool {
    if token.quoted {
        return false;
    }
    let Some((name, _)) = token.text.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn subcommand_matches(rest: &[ShellToken], targets: &[&str], value_flags: &[&str]) -> bool {
    let mut j = 0usize;
    while j < rest.len() {
        let tok = rest[j].text.as_str();
        if targets.contains(&tok) {
            return true;
        }
        if tok == "--" {
            j += 1;
            continue;
        }
        if value_flags.contains(&tok) {
            j += 2;
            continue;
        }
        if tok.starts_with('-') {
            j += 1;
            continue;
        }
        return false;
    }
    false
}

fn git_rest_is_push(rest: &[ShellToken]) -> bool {
    let mut j = 0;
    while j < rest.len() {
        let tok = rest[j].text.as_str();
        if tok == "push" {
            return true;
        }
        if matches!(
            tok,
            "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env"
        ) {
            j += 2;
            continue;
        }
        if tok.starts_with('-') {
            j += 1;
            continue;
        }
        break;
    }
    false
}

fn delete_targets_are_critical(rest: &[ShellToken]) -> bool {
    let home = dirs::home_dir().map(|h| {
        let canon = std::fs::canonicalize(&h).unwrap_or(h);
        canon.to_string_lossy().to_ascii_lowercase()
    });
    let is_top_home_subpath = |rest: &str| -> bool {
        let rem = rest.trim_matches('/');
        rem.is_empty() || rem == "*" || rem == ".*" || !rem.contains('/')
    };
    for token in rest {
        let raw = token.text.as_str();
        if raw.starts_with('-') {
            continue;
        }
        let tok = raw.trim_end_matches('/');
        if matches!(raw, "/" | "/*" | "/." | "/.." | "*" | "." | "..") {
            return true;
        }
        if matches!(raw, "~" | "~/*" | "$home" | "${home}") {
            return true;
        }
        for prefix in ["~/", "$home/", "${home}/"] {
            if let Some(inner) = raw.strip_prefix(prefix)
                && is_top_home_subpath(inner)
            {
                return true;
            }
        }
        if let Some(h) = home.as_deref() {
            let hs = h.trim_end_matches('/');
            if tok == hs {
                return true;
            }
            if let Some(inner) = tok.strip_prefix(&format!("{hs}/"))
                && is_top_home_subpath(inner)
            {
                return true;
            }
        }
        if matches!(tok, "/users" | "/home" | "/root")
            || tok.starts_with("/root/")
            || tok.starts_with("/users/")
            || tok.starts_with("/home/")
        {
            let parts: Vec<&str> = tok.trim_start_matches('/').split('/').collect();
            // /Users/<user> or /Users/<user>/<top-level-dir> is critical; deeper
            // project-local paths are normal work.
            if tok == "/root" || parts.len() <= 3 {
                return true;
            }
        }
        const SYSTEM_DIRS: &[&str] = &[
            "/etc",
            "/usr",
            "/bin",
            "/sbin",
            "/system",
            "/library",
            "/applications",
            "/private/etc",
            "/private/var",
        ];
        if SYSTEM_DIRS
            .iter()
            .any(|d| tok == *d || tok.starts_with(&format!("{d}/")))
        {
            return true;
        }
    }
    false
}

fn permission_command_is_critical_inner(cmd: &str, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let low = cmd.to_ascii_lowercase();
    if low.trim().is_empty() {
        return false;
    }
    if low.contains("--no-preserve-root") {
        return true;
    }
    let raw_tokens = shell_command_tokens(cmd);
    let mut segments: Vec<Vec<ShellToken>> = vec![Vec::new()];
    for mut tok in raw_tokens {
        if !tok.quoted && matches!(tok.text.as_str(), ";" | "&" | "|" | "(" | ")" | "`") {
            segments.push(Vec::new());
            continue;
        }
        tok.text = tok.text.to_ascii_lowercase();
        if let Some(seg) = segments.last_mut() {
            seg.push(tok);
        }
    }
    for seg in segments {
        if seg.is_empty() {
            continue;
        }
        // Skip env-prefixes and transparent wrapper commands at command position.
        let mut i = 0usize;
        loop {
            while i < seg.len() && is_env_assignment(&seg[i]) {
                i += 1;
            }
            if i < seg.len()
                && !seg[i].quoted
                && matches!(
                    seg[i].text.rsplit('/').next().unwrap_or(""),
                    "env" | "command" | "nohup" | "time" | "exec"
                )
            {
                i += 1;
                while i < seg.len() && (seg[i].text.starts_with('-') || is_env_assignment(&seg[i]))
                {
                    i += 1;
                }
                continue;
            }
            break;
        }
        if i >= seg.len() {
            continue;
        }
        let cmd_text = seg[i].text.as_str();
        let cmd_base = cmd_text.rsplit('/').next().unwrap_or(cmd_text);
        match cmd_base {
            "sudo" => return true,
            "sh" | "bash" | "zsh" | "dash" | "ksh" => {
                let mut j = i + 1;
                while j < seg.len() {
                    let tok = seg[j].text.as_str();
                    if tok == "--" {
                        break;
                    }
                    if tok.starts_with('-') && !tok.starts_with("--") && tok[1..].contains('c') {
                        if let Some(next) = seg.get(j + 1)
                            && permission_command_is_critical_inner(&next.text, depth + 1)
                        {
                            return true;
                        }
                        break;
                    }
                    if tok.starts_with('-') {
                        j += 1;
                        continue;
                    }
                    break;
                }
            }
            "git" => {
                if git_rest_is_push(&seg[i + 1..]) {
                    return true;
                }
            }
            "npm" => {
                if subcommand_matches(
                    &seg[i + 1..],
                    &["publish"],
                    &[
                        "--workspace",
                        "-w",
                        "--prefix",
                        "--registry",
                        "--userconfig",
                        "--cache",
                        "--loglevel",
                        "--omit",
                        "--include",
                    ],
                ) {
                    return true;
                }
            }
            "cargo" => {
                if subcommand_matches(
                    &seg[i + 1..],
                    &["publish"],
                    &[
                        "-c",
                        "--manifest-path",
                        "--package",
                        "-p",
                        "--config",
                        "--target",
                        "--target-dir",
                        "--registry",
                        "--index",
                        "--token",
                    ],
                ) {
                    return true;
                }
            }
            "docker" => {
                if subcommand_matches(
                    &seg[i + 1..],
                    &["push", "rm", "rmi", "prune"],
                    &[
                        "--context",
                        "-c",
                        "--config",
                        "--log-level",
                        "-l",
                        "--host",
                        "-h",
                        "--tlscacert",
                        "--tlscert",
                        "--tlskey",
                    ],
                ) {
                    return true;
                }
            }
            "twine" => {
                if subcommand_matches(
                    &seg[i + 1..],
                    &["upload"],
                    &["-r", "--repository", "--repository-url", "-u", "-p"],
                ) {
                    return true;
                }
            }
            "terraform" => {
                if subcommand_matches(&seg[i + 1..], &["apply", "destroy"], &[]) {
                    return true;
                }
            }
            "kubectl" => {
                if subcommand_matches(
                    &seg[i + 1..],
                    &["delete"],
                    &[
                        "-n",
                        "--namespace",
                        "--context",
                        "--cluster",
                        "--user",
                        "--kubeconfig",
                        "-s",
                        "--server",
                        "--token",
                        "--as",
                        "--as-group",
                        "--request-timeout",
                        "--cache-dir",
                    ],
                ) {
                    return true;
                }
            }
            "helm" => {
                if subcommand_matches(
                    &seg[i + 1..],
                    &["uninstall"],
                    &[
                        "-n",
                        "--namespace",
                        "--kube-context",
                        "--kubeconfig",
                        "--registry-config",
                        "--repository-cache",
                        "--repository-config",
                    ],
                ) {
                    return true;
                }
            }
            "rm" | "rmdir" | "unlink" | "shred" | "del"
                if delete_targets_are_critical(&seg[i + 1..]) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// Heuristic classifier for operations that must not be silently auto-approved
/// in Auto mode. Normal work (including `rm -rf /tmp/foo`) stays automatic;
/// home/root/system deletion, `sudo`, `git push`, production/publish/deploy
/// commands, shell-wrapper payloads (`sh -c ...`) and env-prefixed commands
/// require an explicit Allow decision.
pub(crate) fn permission_command_is_critical(detail: Option<&str>) -> bool {
    detail.is_some_and(|cmd| permission_command_is_critical_inner(cmd, 0))
}

fn pick_allow_option(options: &[PermissionOption], always: bool) -> AcpPermissionOutcome {
    let preferred = if always {
        ["allow_always", "allow_once"]
    } else {
        ["allow_once", "allow_always"]
    };
    for want in preferred {
        if let Some(opt) = options.iter().find(|o| o.kind == want) {
            return AcpPermissionOutcome::Selected {
                option_id: opt.option_id.clone(),
            };
        }
    }
    if let Some(opt) = options.iter().find(|o| o.kind.starts_with("allow")) {
        return AcpPermissionOutcome::Selected {
            option_id: opt.option_id.clone(),
        };
    }
    if let Some(first) = options.first() {
        return AcpPermissionOutcome::Selected {
            option_id: first.option_id.clone(),
        };
    }
    AcpPermissionOutcome::Cancelled
}

fn pick_reject_option(options: &[PermissionOption]) -> AcpPermissionOutcome {
    if let Some(opt) = options
        .iter()
        .find(|o| o.kind.starts_with("reject") || o.kind.starts_with("deny"))
    {
        return AcpPermissionOutcome::Selected {
            option_id: opt.option_id.clone(),
        };
    }
    AcpPermissionOutcome::Cancelled
}

pub(crate) fn cap_verify_output(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars {
        return raw.to_string();
    }
    let keep = max_chars.saturating_sub(32);
    let tail: String = raw.chars().skip(total - keep).collect();
    format!("… [truncated {total} chars]\n{tail}")
}

fn filter_model_list<'a>(models: &'a [String], filter: &str) -> Vec<&'a str> {
    let q = filter.trim().to_ascii_lowercase();
    if q.is_empty() {
        return models.iter().map(String::as_str).collect();
    }
    models
        .iter()
        .filter(|m| m.to_ascii_lowercase().contains(&q))
        .map(String::as_str)
        .collect()
}

/// Derive a clean, short tab title from a directory path (`~` for home,
/// otherwise the directory basename, or `/` for filesystem root).
pub(crate) fn folder_title_for_cwd(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && path == home
    {
        return "~".to_string();
    }
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return clamp_text(trimmed, 40);
        }
    }
    let fallback = path.to_string_lossy();
    if fallback.is_empty() {
        "shell".to_string()
    } else {
        clamp_text(&fallback, 40)
    }
}

/// Returns true if an OSC 0/2 title is a generic shell/path prompt title rather
/// than an interactive agent/app session title (such as `"Claude Code - ..."`).
pub(crate) fn is_generic_shell_title(title: &str, cwd: &Path) -> bool {
    let t = title.trim();
    if t.is_empty() {
        return true;
    }
    let low = t.to_ascii_lowercase();
    let base_cmd = low.split_whitespace().next().unwrap_or("");
    let shell_name = base_cmd
        .trim_start_matches('-')
        .rsplit('/')
        .next()
        .unwrap_or(base_cmd);
    if matches!(
        shell_name,
        "zsh" | "bash" | "fish" | "sh" | "dash" | "tcsh" | "csh" | "ksh" | "login" | "shell"
    ) && !t.contains(' ')
    {
        return true;
    }
    if t.starts_with('~')
        || t.starts_with('/')
        || t.starts_with("./")
        || t.starts_with("../")
        || t.contains(":~")
        || (!low.contains("://") && t.contains(":/"))
    {
        return true;
    }
    let folder = folder_title_for_cwd(cwd);
    t.eq_ignore_ascii_case(&folder)
}

/// Append CLI arguments for the selected `model` and `effort` level for known
/// coding-agent CLIs. Unknown CLIs and unsupported effort flags are passed via
/// `KONSOL_AGENT_MODEL` / `KONSOL_AGENT_EFFORT` env vars instead so agents
/// never fail to start on an unrecognized flag.
pub(crate) fn append_model_effort_args(
    args: &mut Vec<String>,
    agent: Option<&str>,
    model: Option<&str>,
    effort: EffortLevel,
) {
    let Some(agent_name) = agent else {
        return;
    };
    let clean_model = model
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "default");
    match agent_name {
        "claude" => {
            if let Some(m) = clean_model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            if effort != EffortLevel::Default {
                args.push("--effort".to_string());
                args.push(effort.as_str().to_string());
            }
        }
        "codex" => {
            if let Some(m) = clean_model {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            if effort != EffortLevel::Default {
                // `max` exists from gpt-5.6 on; without a chosen model the
                // user's default may be older.
                let has_max = clean_model.is_some_and(|m| {
                    m.starts_with("gpt-") && (!m.starts_with("gpt-5") || m.starts_with("gpt-5.6"))
                });
                let codex_effort = match effort {
                    EffortLevel::Max if !has_max => "xhigh",
                    other => other.as_str(),
                };
                args.push("-c".to_string());
                args.push(format!("model_reasoning_effort=\"{codex_effort}\""));
            }
        }
        "opencode" => {
            // Interactive `opencode` (v2+) rejects `-m` / `--model` on the top-level CLI
            // (`-m` is only accepted by `opencode run`). Model and effort variant are
            // injected via `OPENCODE_CONFIG_CONTENT` JSON (`build_opencode_config_content`)
            // so both v1 and v2 interactive sessions + ACP pick them up cleanly.
        }
        "antigravity" | "agy" => {
            if let Some(m) = clean_model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            if effort != EffortLevel::Default {
                args.push("--effort".to_string());
                args.push(effort.as_str().to_string());
            }
        }
        _ => {}
    }
}

/// Build an `OPENCODE_CONFIG_CONTENT` JSON payload combining per-task Konsol MCP
/// registration and the selected model / effort variant (`provider/model#effort`).
/// Returns `None` if neither an MCP URL nor a non-default model is provided.
pub(crate) fn build_opencode_config_content(
    mcp_url: Option<&str>,
    model: Option<&str>,
    effort: EffortLevel,
    plugin: Option<serde_json::Value>,
) -> Option<String> {
    let mut root = serde_json::Map::new();
    if let Some(url) = mcp_url.map(str::trim).filter(|u| !u.is_empty()) {
        root.insert(
            "mcp".to_string(),
            json!({
                "konsol": {
                    "type": "remote",
                    "url": url,
                }
            }),
        );
    }
    if let Some(m) = model
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "default")
    {
        let value = if effort != EffortLevel::Default && !m.contains('#') {
            format!("{m}#{}", effort.as_str())
        } else {
            m.to_string()
        };
        root.insert("model".to_string(), serde_json::Value::String(value));
    }
    if let Some(plugin) = plugin {
        root.insert("plugins".to_string(), json!([plugin]));
    }
    if root.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(root).to_string())
    }
}

/// Detect (and cache) whether the installed `opencode` binary supports `--standalone`
/// (OpenCode v2+), which ensures per-tab `OPENCODE_CONFIG_CONTENT` is honored instead
/// of attaching to a shared background server.
fn opencode_supports_standalone(program: &str) -> bool {
    agent_link::cli_help(program).contains("--standalone")
}

/// A tab still works without its hooks, so failures are only logged.
fn logged<T>(result: std::io::Result<T>) -> Option<T> {
    result
        .inspect_err(|err| tracing::warn!("agent link files not written: {err}"))
        .ok()
}
