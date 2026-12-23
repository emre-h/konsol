//! View-model passed from the application to the pure renderer.

use konsol_core::{
    ActivityEvent, AgentColor, Focus, OrchestrationMode, RemoteKind, Side, Task, TaskStatus, Tone,
    ToolbarScope, Widget,
};
use konsol_term::TerminalHandle;
use ratatui::layout::Rect;

use crate::theme::Theme;

/// Static information available to widgets in a panel.
#[derive(Clone, Copy)]
pub struct PanelData<'a> {
    pub tasks: &'a [Task],
    pub activity: &'a [ActivityEvent],
    pub workspace: &'a str,
    pub tab_title: &'a str,
    pub terminal_program: &'a str,
    pub mcp_url: Option<&'a str>,
    pub agents: &'a [AgentView<'a>],
}

#[derive(Clone, Copy)]
pub struct AgentView<'a> {
    pub name: &'a str,
    pub command: &'a str,
}

/// One user-opened terminal in the left navigation.
pub struct NavShell<'a> {
    pub tab_id: &'a str,
    pub title: &'a str,
    pub alive: bool,
    pub active: bool,
}

/// One orchestration task in the left navigation tree (depth = lineage level).
pub struct NavTask<'a> {
    pub task_id: &'a str,
    pub title: &'a str,
    pub status: TaskStatus,
    pub depth: usize,
    pub tab_id: Option<&'a str>,
    pub active: bool,
    pub queued: usize,
    pub is_acp: bool,
    pub pending_perms: usize,
}

/// One member agent listed under an Orchestration in the left navigation.
pub struct NavOrchAgent<'a> {
    pub agent_id: &'a str,
    pub agent: &'a str,
    pub role_title: &'a str,
    pub status: Option<TaskStatus>,
    pub tab_id: Option<&'a str>,
    pub active: bool,
}

/// One dedicated Orchestration workspace in the left navigation.
pub struct NavOrch<'a> {
    pub orch_id: &'a str,
    pub name: &'a str,
    pub active: bool,
    pub running_count: usize,
    pub total_agents: usize,
    pub agents: Vec<NavOrchAgent<'a>>,
}

/// One saved Project directory shown under `Projects` in the left navigation,
/// with its Orchestrations indented 2 spaces underneath.
pub struct NavProject<'a> {
    pub project_id: &'a str,
    pub name: &'a str,
    pub active: bool,
    pub orchestrations: Vec<NavOrch<'a>>,
    /// Terminals opened for this project.
    pub shells: Vec<NavShell<'a>>,
    /// `None` if the file manager is off.
    pub files: Option<NavFiles<'a>>,
}

/// One saved Remote SSH/SFTP connection shown under `Remote` in the left nav.
/// The "Files" list of a project.
#[derive(Default)]
pub struct NavFiles<'a> {
    pub open: bool,
    /// Whether names that start with a dot are shown.
    pub hidden: bool,
    pub rows: Vec<NavFile<'a>>,
}

pub struct NavFile<'a> {
    /// Empty for a remark.
    pub id: String,
    pub name: &'a str,
    pub depth: usize,
    /// Whether it is unfolded, if it is a folder.
    pub folder: Option<bool>,
    pub active: bool,
    pub dirty: bool,
}

pub struct NavRemote<'a> {
    pub remote_id: &'a str,
    pub name: &'a str,
    pub kind: RemoteKind,
}

/// Fixed navigation shown at the top of the left panel: user shells and the
/// projects/orchestrations tree with "+ New shell", "+ New", and "≡ List".
#[derive(Default)]
pub struct NavModel<'a> {
    /// Terminals that belong to no project shown here.
    pub shells: Vec<NavShell<'a>>,
    pub projects: Vec<NavProject<'a>>,
    pub total_projects: usize,
    pub orchestrations: Vec<NavOrch<'a>>,
    pub tasks: Vec<NavTask<'a>>,
    pub remotes: Vec<NavRemote<'a>>,
}

pub struct PanelModel<'a> {
    pub side: Side,
    pub title: &'a str,
    pub widgets: &'a [Widget],
    pub data: PanelData<'a>,
    pub scroll: u16,
    pub selected: Option<&'a str>,
    pub focused: bool,
    pub nav: Option<NavModel<'a>>,
}

/// Structured transcript view for ACP-driven agent tabs.
pub struct AcpTranscriptView<'a> {
    pub entries: &'a crate::transcript::Transcript,
    /// Rows scrolled up from the bottom.
    pub scroll: usize,
    /// Keep this content row on top instead of following the bottom, so new
    /// output does not move text that is being read or selected.
    pub pinned_top: Option<usize>,
    pub input: &'a str,
    pub input_cursor: usize,
    pub pending_permissions: usize,
    pub session_id: Option<&'a str>,
}

/// Aggregate live statistics shown on an Orchestration dashboard screen.
#[derive(Debug, Clone, Default)]
pub struct OrchestrationStats {
    pub total_agents: usize,
    pub running: usize,
    pub waiting: usize,
    pub done: usize,
    pub failed: usize,
    pub idle: usize,
    pub worktrees: usize,
    pub messages: usize,
    pub pending_approvals: usize,
    pub verified_passed: usize,
    pub verified_total: usize,
    pub total_bytes: u64,
    pub elapsed_secs: u64,
}

/// One agent card rendered inside an Orchestration dashboard screen.
pub struct OrchestrationAgentCard<'a> {
    pub id: &'a str,
    pub agent: &'a str,
    pub role_title: &'a str,
    pub role_tone: Tone,
    pub role_preview: &'a str,
    pub is_custom_role: bool,
    pub model: &'a str,
    pub effort: &'a str,
    pub worktree: bool,
    pub worktree_branch: Option<&'a str>,
    pub runtime_label: &'a str,
    pub color: AgentColor,
    pub status: Option<TaskStatus>,
    pub tab_id: Option<&'a str>,
    pub bytes_read: u64,
    pub note: Option<&'a str>,
    pub selected: bool,
    /// Focused interactive cell on the selected row:
    /// 0=Role, 1=Model, 2=Effort, 3=Worktree, 4=Mode/Runtime, 5=Color, 6=Start/Open, 7=Remove.
    pub focused_field: Option<usize>,
}

/// Which sub-view is active inside an Orchestration screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OrchestrationTab {
    #[default]
    Overview,
    Comms,
}

/// Filter applied to the Agent Comms timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommsFilter {
    #[default]
    All,
    Direct,
    Broadcast,
}

/// Compact per-agent communication chip shown at the top of the Comms UI.
pub struct CommsAgentSummary {
    pub target_index: usize,
    pub label: String,
    pub tone: Tone,
    pub color: AgentColor,
    pub running: bool,
    /// Current tracked task status (None when the roster member was never started).
    pub status: Option<TaskStatus>,
    pub sent: usize,
    pub received: usize,
    pub is_selected_target: bool,
}

/// One formatted inter-agent message shown in the Orchestration Comms UI.
pub struct CommsMessageView {
    pub at: String,
    pub from_label: String,
    pub from_tone: Tone,
    pub from_color: AgentColor,
    pub to_label: String,
    pub to_tone: Tone,
    pub to_color: AgentColor,
    pub text: String,
    pub read: bool,
    pub is_broadcast: bool,
    pub is_from_user: bool,
    pub is_result: bool,
}

/// One dynamically delegated task (e.g. a child spawned by the Lead agent via
/// `delegate_task`) shown in the Orchestration overview.
pub struct DelegatedTaskView<'a> {
    pub task_id: &'a str,
    pub title: &'a str,
    pub agent: Option<&'a str>,
    pub role: Option<&'a str>,
    pub status: TaskStatus,
    /// Nesting depth below the roster member that owns the tree (0 = direct child).
    pub depth: usize,
    pub tab_id: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub note: Option<&'a str>,
}

/// Dedicated per-orchestration workspace UI rendered in the center pane.
pub struct OrchestrationView<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub goal: Option<&'a str>,
    pub run_number: u32,
    pub backlog: Vec<&'a str>,
    pub run_completed: bool,
    pub run_stopped: bool,
    pub run_failed: bool,
    pub cwd: &'a str,
    pub in_git_repo: bool,
    pub mode: OrchestrationMode,
    pub has_lead: bool,
    pub active_tab: OrchestrationTab,
    pub stats: OrchestrationStats,
    pub agents: Vec<OrchestrationAgentCard<'a>>,
    /// Tasks spawned dynamically under room members (Lead's delegated children,
    /// grandchildren, ...). Empty in plain parallel rooms without delegation.
    pub delegated: Vec<DelegatedTaskView<'a>>,
    pub comms: Vec<CommsMessageView>,
    pub comms_agents: Vec<CommsAgentSummary>,
    pub comms_filter: CommsFilter,
    pub comms_target_label: &'a str,
    /// Selected recipient: 0 = everyone, else a `CommsAgentSummary::target_index`.
    pub comms_target: usize,
    /// Recipient index of the lead agent, if the room has one.
    pub comms_lead: Option<usize>,
    pub comms_input: &'a str,
    pub comms_cursor: usize,
    pub comms_composing: bool,
    pub scroll: usize,
}

/// One button rendered inside the customizable Action Ribbon (toolbar).
pub struct ToolbarButtonView<'a> {
    pub id: &'a str,
    pub scope: ToolbarScope,
    pub label: &'a str,
    pub icon: &'a [String],
    pub description: Option<&'a str>,
    pub tone: Tone,
    pub icon_only: bool,
    /// How its last command goes: symbol and tone.
    pub mark: Option<(&'static str, Tone)>,
}

/// View model for the customizable Action Ribbon between the top tab bar and
/// the main workspace/terminal area.
#[derive(Default)]
pub struct ToolbarView<'a> {
    pub project_name: Option<&'a str>,
    pub buttons: Vec<ToolbarButtonView<'a>>,
    pub multiline: bool,
    /// True while the Action Ribbon is in mouse edit/reorder mode.
    pub edit_mode: bool,
    /// Show the far-right Usage button (Settings → Usage button, default ON).
    pub show_usage: bool,
    /// Show the button that opens the clipboard history.
    pub show_clipboard: bool,
}

/// One row in the Action Bar scope picker overlay (General or a project).
pub struct ToolbarScopeOption {
    pub label: String,
    pub detail: String,
    pub active: bool,
}

/// Summary row for one Orchestration inside a Project Overview screen.
pub struct ProjectOrchSummary<'a> {
    pub orch_id: &'a str,
    pub name: &'a str,
    pub goal: Option<&'a str>,
    pub running: usize,
    pub total: usize,
}

/// Dedicated Project Overview & Action Ribbon customization screen.
pub struct ProjectView<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    pub git_branch: Option<&'a str>,
    pub orchestrations: Vec<ProjectOrchSummary<'a>>,
    pub project_toolbar: Vec<ToolbarButtonView<'a>>,
    pub global_toolbar: Vec<ToolbarButtonView<'a>>,
    pub scroll: usize,
}

pub struct CenterModel<'a> {
    pub title: &'a str,
    pub program: &'a str,
    pub handle: Option<&'a TerminalHandle>,
    /// For programs that scroll by themselves.
    pub grip: Grip,
    pub transcript: Option<AcpTranscriptView<'a>>,
    pub orchestration: Option<OrchestrationView<'a>>,
    pub project: Option<ProjectView<'a>>,
    pub editor: Option<crate::editor::EditorView<'a>>,
    pub error: Option<&'a str>,
    pub focused: bool,
    pub status_text: &'a str,
    pub status_tone: Tone,
}

pub struct TabChip<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub alive: bool,
    pub active: bool,
    /// Set while the agent waits for the user.
    pub attention: Option<Tone>,
}

pub struct PickerItem<'a> {
    pub name: &'a str,
    pub command: &'a str,
    pub description: &'a str,
    pub available: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogStep {
    Name,
    Agent,
    Prompt,
}

pub struct NewThreadModel<'a> {
    pub step: DialogStep,
    pub name: &'a str,
    pub name_cursor: usize,
    pub prompt: &'a str,
    pub prompt_cursor: usize,
    /// Currently highlighted agent preset name.
    pub agent: &'a str,
    pub selected_agent: usize,
    pub items: Vec<PickerItem<'a>>,
    pub worktree: bool,
    /// False when the active workspace is not a git repository.
    pub worktree_enabled: bool,
    pub error: Option<&'a str>,
}

/// Mouse text selection inside the center pane as `(column, content row)`, so it
/// stays on its text while the pane scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    pub start: (u16, usize),
    pub end: (u16, usize),
    /// Outside the scrollable part (e.g. the prompt line): rows count from the
    /// top of the pane and never scroll.
    pub fixed: bool,
}

/// Scroll state of the rendered center pane. `rect` is the scrollable part and
/// `top` the content row shown in its first line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollArea {
    pub rect: ratatui::layout::Rect,
    pub top: usize,
    pub max_top: usize,
}

/// The grip of a program that scrolls by itself.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Grip {
    /// Its first row while it is held.
    pub held: Option<u16>,
    /// Part of the way from the end (0) to the start (1).
    pub up: f32,
}

impl Grip {
    /// Rows it covers between the arrows of `bar`.
    pub fn rows(&self, bar: ratatui::layout::Rect) -> std::ops::Range<u16> {
        let len = 3.min(bar.height.saturating_sub(2));
        let first = bar.y + 1;
        let last = (bar.bottom() - 1).saturating_sub(len).max(first);
        let way = f32::from(last - first);
        let mut start = last - (way * self.up.clamp(0.0, 1.0)).round() as u16;
        if self.up > 0.0 && last > first {
            start = start.min(last - 1);
        }
        let start = self.held.unwrap_or(start).clamp(first, last);
        start..start + len
    }

    /// Part of the way at which the grip starts in row `start`.
    pub fn part_at(bar: ratatui::layout::Rect, start: u16) -> f32 {
        let end = Grip::default().rows(bar).start;
        let way = end - (bar.y + 1);
        if way == 0 {
            return 0.0;
        }
        f32::from(end.saturating_sub(start).min(way)) / f32::from(way)
    }
}

impl ScrollArea {
    /// First row and height of the scrollbar's handle within `rect`.
    pub fn handle(&self) -> Option<(u16, u16)> {
        let height = usize::from(self.rect.height);
        if self.max_top == 0 || height < 2 {
            return None;
        }
        // Two rows are easier to take than one.
        let least = if height >= 6 { 2 } else { 1 };
        let len = (height * height / (height + self.max_top)).clamp(least, height - 1);
        let free = height - len;
        let mut start = (self.top * free + self.max_top / 2) / self.max_top;
        // Only touch an end when there is nothing more in that direction.
        if self.top > 0 && free > 1 {
            start = start.max(1);
        }
        if self.top < self.max_top && free > 1 {
            start = start.min(free - 1);
        }
        Some((start.min(free) as u16, len as u16))
    }

    /// Content row to show at the top when the handle is moved to `start`.
    pub fn top_at(&self, start: u16) -> usize {
        let Some((_, len)) = self.handle() else {
            return self.top;
        };
        let free = usize::from(self.rect.height - len);
        (usize::from(start).min(free) * self.max_top + free / 2) / free
    }
}

impl TextSelection {
    /// Return endpoints ordered top-to-bottom, left-to-right as `((col, row), (col, row))`.
    pub fn normalized(&self) -> ((u16, usize), (u16, usize)) {
        if (self.start.1, self.start.0) <= (self.end.1, self.end.0) {
            (self.start, self.end)
        } else {
            (self.end, self.start)
        }
    }

    pub fn is_non_empty(&self) -> bool {
        self.start != self.end
    }
}

/// One ACP adapter / plugin entry rendered in the Plugins installer dialog.
pub struct PluginItem<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub binary: &'a str,
    pub install_cmd: &'a str,
    pub installed: bool,
    pub installing: bool,
    pub status_note: Option<&'a str>,
}

pub struct FolderEntryView<'a> {
    pub name: &'a str,
    pub is_parent: bool,
}

pub struct ProjectListItem<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub path: &'a str,
    pub orch_count: usize,
    pub toolbar_count: usize,
    pub hidden: bool,
}

pub enum OverlayModel<'a> {
    Palette(crate::palette::PaletteView<'a>),
    Color(crate::color::ColorView<'a>),
    Form(crate::palette::FormView<'a>),
    Update(crate::update::UpdateView),
    Help,
    AgentPicker {
        selected: usize,
        items: Vec<PickerItem<'a>>,
    },
    Rename {
        heading: &'a str,
        current_name: &'a str,
        value: &'a str,
        cursor: usize,
    },
    McpInfo {
        url: Option<&'a str>,
        lines: Vec<&'a str>,
    },
    NewThread(NewThreadModel<'a>),
    NewOrchestration {
        step: usize,
        name: &'a str,
        name_cursor: usize,
        goal: &'a str,
        goal_cursor: usize,
        error: Option<&'a str>,
    },
    OrchAddAgent {
        orch_name: &'a str,
        selected: usize,
        items: Vec<PickerItem<'a>>,
    },
    OrchRolePicker {
        agent_label: &'a str,
        selected: usize,
        items: Vec<(&'a str, &'a str, Tone)>,
        custom_mode: bool,
        custom_field: usize,
        custom_title: &'a str,
        custom_title_cursor: usize,
        custom_instructions: &'a str,
        custom_instructions_cursor: usize,
        error: Option<&'a str>,
    },
    OrchModelPicker {
        agent_label: &'a str,
        selected: usize,
        models: Vec<&'a str>,
        filter: &'a str,
        filter_cursor: usize,
        source: &'a str,
        loading: bool,
        custom_mode: bool,
        custom_value: &'a str,
        custom_value_cursor: usize,
    },
    OrchEffortPicker {
        agent_label: &'a str,
        selected: usize,
    },
    OrchColorPicker {
        agent_label: &'a str,
        selected: usize,
    },
    OrchEditGoal {
        orch_name: &'a str,
        value: &'a str,
        cursor: usize,
    },
    OrchAddGoal {
        orch_name: &'a str,
        value: &'a str,
        cursor: usize,
        is_edit: bool,
    },
    OrchNextGoal {
        orch_name: &'a str,
        goal: &'a str,
        summary: &'a str,
        backlog_len: usize,
        selected: usize,
    },
    ConfirmDeleteOrchestration {
        orch_name: &'a str,
        cwd: &'a str,
        agent_count: usize,
        running_count: usize,
        is_legacy_task: bool,
        is_project: bool,
        confirm_input: &'a str,
        confirm_input_cursor: usize,
        error: Option<&'a str>,
    },
    ConfirmRemoveAgent {
        orch_name: &'a str,
        agent_label: &'a str,
        role_title: &'a str,
        /// 0 = Remove, 1 = Cancel.
        selected: usize,
    },
    ConfirmDeleteRemote {
        name: &'a str,
        /// 0 = Delete, 1 = Cancel.
        selected: usize,
    },
    Plugins {
        selected: usize,
        items: Vec<PluginItem<'a>>,
    },
    Settings(Box<crate::settings::SettingsView<'a>>),
    FolderPicker {
        current_dir: &'a str,
        entries: Vec<FolderEntryView<'a>>,
        selected: usize,
        show_hidden: bool,
        creating_folder: bool,
        new_folder_name: &'a str,
        new_folder_name_cursor: usize,
        path_input: &'a str,
        path_cursor: usize,
        editing_path: bool,
        error: Option<&'a str>,
    },
    ProjectsList {
        items: Vec<ProjectListItem<'a>>,
        selected: usize,
        filter: &'a str,
        filter_cursor: usize,
    },
    ToolbarEditor {
        is_edit: bool,
        scope: ToolbarScope,
        label: &'a str,
        label_cursor: usize,
        icon_input: &'a str,
        icon_input_cursor: usize,
        command: &'a str,
        command_cursor: usize,
        tone: Tone,
        icon_only: bool,
        active_field: usize,
        error: Option<&'a str>,
    },
    ToolbarScopePicker {
        selected: usize,
        items: Vec<ToolbarScopeOption>,
    },
    TaskManager(TaskManagerView),
    ToolbarInfo,
    Usage(UsageView),
    CustomDialog {
        title: String,
        body: String,
        fields: Vec<DialogFieldView>,
        buttons: Vec<DialogButtonView>,
        action_preview: Option<String>,
        action_preview_critical: bool,
        error: Option<&'a str>,
    },
    ConfirmDialogCommand {
        dialog_title: &'a str,
        button_label: &'a str,
        preview: String,
        /// 0 = Run once, 1 = Cancel.
        selected: usize,
    },
    RemoteEditor {
        is_edit: bool,
        kind: RemoteKind,
        name: &'a str,
        name_cursor: usize,
        host: &'a str,
        host_cursor: usize,
        user: &'a str,
        user_cursor: usize,
        port: &'a str,
        port_cursor: usize,
        identity_file: &'a str,
        identity_file_cursor: usize,
        active_field: usize,
        error: Option<&'a str>,
    },
    ConfirmQuit {
        /// 0 = OK (close Konsol), 1 = Cancel.
        selected: usize,
        /// Whether the tabs open again at the next start, if that is asked.
        reopen: Option<bool>,
        open_tabs: usize,
        running_processes: usize,
    },
}

pub struct DialogFieldView {
    pub label: String,
    pub value: String,
    pub placeholder: String,
    pub cursor: usize,
    pub focused: bool,
}

pub struct DialogButtonView {
    pub label: String,
    pub tone: Tone,
    pub focused: bool,
}

pub struct UsageWindowView {
    pub label: String,
    pub percent: f32,
    pub reset: String,
    pub detail: Option<String>,
}

pub struct UsageAgentView {
    pub name: String,
    pub subtitle: String,
    pub windows: Vec<UsageWindowView>,
    pub notes: Vec<String>,
    pub error: Option<String>,
    pub updated: String,
}

pub struct UsageView {
    pub agents: Vec<UsageAgentView>,
    pub loading: bool,
    pub updated_at: String,
}

/// One row in the Agent Tasks section of the Deployed Tasks manager overlay.
#[derive(Debug)]
pub struct TaskManagerRow {
    pub task_id: String,
    pub title: String,
    pub status: String,
    pub status_tone: Tone,
    pub cpu: String,
    pub ram: String,
    pub pid: Option<u32>,
}

/// One row in the Agent-Started Tasks section (e.g. `localhost:3000` dev
/// servers or listening child services spawned by an agent/tab).
#[derive(Debug)]
pub struct SpawnedTaskRow {
    pub pid: u32,
    pub owner_tab_id: String,
    pub owner_task_id: Option<String>,
    pub endpoint: String,
    pub detail: String,
    pub status: String,
    pub status_tone: Tone,
    pub cpu: String,
    pub ram: String,
}

/// View model for the top-bar Deployed Tasks / system monitor overlay.
pub struct TaskManagerView {
    pub rows: Vec<TaskManagerRow>,
    pub spawned: Vec<SpawnedTaskRow>,
    pub selected: usize,
    pub stats_line: String,
}

pub struct ScreenModel<'a> {
    pub theme: &'a Theme,
    pub brand: &'a str,
    /// Button for a new release.
    pub update: Option<&'a str>,
    pub tabs: Vec<TabChip<'a>>,
    pub active_tab: usize,
    pub toolbar: ToolbarView<'a>,
    pub left: Option<PanelModel<'a>>,
    pub right: Option<PanelModel<'a>>,
    pub center: Option<CenterModel<'a>>,
    pub focus: Focus,
    pub prefix: bool,
    pub zoom: bool,
    pub left_collapsed: bool,
    pub hint: &'a str,
    pub right_status: &'a str,
    pub toast: Option<(&'a str, Tone)>,
    pub overlay: Option<OverlayModel<'a>>,
    pub overlay_scroll: u16,
    pub overlay_follow_focus: bool,
    pub left_width: u16,
    pub right_width: u16,
    pub selection: Option<TextSelection>,
    pub plugins_installed: usize,
    pub plugins_total: usize,
    /// Number of live/deployed tasks shown in the top-bar Deployed Tasks chip.
    pub deployed_tasks: usize,
}

/// Interaction regions captured while rendering. The app stores these to
/// resolve mouse clicks, panel selection and scroll limits.
#[derive(Debug, Clone, Default)]
pub struct UiHits {
    pub tabs: Vec<(Rect, String)>,
    pub plus: Option<Rect>,
    pub settings: Option<Rect>,
    pub update: Option<Rect>,
    pub plugins: Option<Rect>,
    /// Top-bar clickable "Deployed tasks: N" chip.
    pub deployed_tasks: Option<Rect>,
    /// Clickable buttons inside the customizable Action Ribbon.
    pub toolbar_hits: Vec<(Rect, String)>,
    /// Top-bar toggle button that collapses/expands the left menu.
    pub left_toggle: Option<Rect>,
    /// Vertical divider between the left panel and center (drag to resize).
    pub left_resize: Option<Rect>,
    pub left_rect: Option<Rect>,
    pub center_rect: Option<Rect>,
    pub center_inner: Option<Rect>,
    pub center_lines: Vec<String>,
    pub center_scroll: Option<ScrollArea>,
    /// Scrollbar at the right edge of the center pane.
    pub scroll_bar: Option<Rect>,
    /// In its place for programs that scroll by themselves: up and down.
    pub scroll_arrows: Option<Rect>,
    pub right_rect: Option<Rect>,
    /// Every clickable line in each panel: (absolute line index, action id).
    pub action_positions: [Vec<(u16, String)>; 2],
    /// Unique action ids in visual order, used for keyboard navigation.
    pub action_order: [Vec<String>; 2],
    /// Visible clickable line rects.
    pub action_rects: [Vec<(Rect, String)>; 2],
    pub max_scroll: [u16; 2],
    pub applied_scroll: [u16; 2],
    pub view_height: [u16; 2],
    /// Clickable tab close buttons ("×") in the top bar and left navigation:
    /// (rect, tab id).
    pub close_tab_rects: Vec<(Rect, String)>,
    /// Clickable rows/buttons inside overlays.
    pub overlay_hits: Vec<(Rect, String)>,
    /// Text of the editor, its line numbers and its scroll bar.
    pub editor_text: Option<Rect>,
    pub editor_gutter: Option<Rect>,
    pub editor_bar: Option<Rect>,
    /// Clickable buttons/badges inside the center Orchestration UI.
    pub center_hits: Vec<(Rect, String)>,
}

impl UiHits {
    pub fn action_at(&self, side: Side, x: u16, y: u16) -> Option<&str> {
        let pos = ratatui::layout::Position::new(x, y);
        self.action_rects[side.index()]
            .iter()
            .find(|(rect, _)| rect.contains(pos))
            .map(|(_, id)| id.as_str())
    }
}
