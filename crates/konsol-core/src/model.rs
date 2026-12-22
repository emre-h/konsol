//! UI schema, orchestration records and other domain types.
//!
//! Side panels are fully declarative: agents (or the user) push [`Widget`]s
//! into a [`Panel`] over MCP, and buttons inside `actions` widgets carry an
//! [`ActionSpec`] that Konsol executes when the button is clicked.

use serde::{Deserialize, Serialize};

use crate::ids::{is_valid_id, truncate_chars};

fn yes() -> bool {
    true
}

/// Semantic colour name used by widgets and records.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    #[default]
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
    Info,
    Muted,
}

impl Tone {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "neutral" | "default" => Some(Self::Neutral),
            "accent" | "primary" | "blue" => Some(Self::Accent),
            "success" | "green" | "ok" => Some(Self::Success),
            "warning" | "warn" | "yellow" => Some(Self::Warning),
            "danger" | "error" | "red" => Some(Self::Danger),
            "info" | "cyan" => Some(Self::Info),
            "muted" | "dim" | "gray" | "grey" => Some(Self::Muted),
            _ => None,
        }
    }
}

/// Which sidebar a panel lives in.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "left" | "l" => Some(Self::Left),
            "right" | "r" => Some(Self::Right),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Right => 1,
        }
    }
}

/// Keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Left,
    Center,
    Right,
}

impl Focus {
    pub fn next(self) -> Self {
        match self {
            Self::Left => Self::Center,
            Self::Center => Self::Right,
            Self::Right => Self::Left,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Center => Self::Left,
            Self::Right => Self::Center,
        }
    }
}

/// A button in an `actions` widget. `id` doubles as the action id passed to
/// `action_invoke`; Konsol assigns one when omitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Button {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
    pub action: ActionSpec,
}

/// Declarative side-effect executed when a button is pressed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionSpec {
    /// Type text into the terminal of the tab that owns the button and
    /// optionally submit it with Enter.
    TerminalInput {
        text: String,
        #[serde(default = "yes")]
        submit: bool,
    },
    /// Open a new tab running an agent preset, a shell command, or the shell.
    OpenTab {
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    /// Start a tracked shell command task.
    RunCommand {
        title: String,
        command: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        worktree: bool,
        #[serde(default)]
        activate: bool,
    },
    /// Start a tracked coding-agent task, optionally in a fresh git worktree.
    AgentTask {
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
        #[serde(default = "yes")]
        activate: bool,
    },
    /// Show a toast in the status bar.
    Notify {
        message: String,
        #[serde(default)]
        level: Option<Tone>,
    },
    /// Switch to another tab (id, title or 1-based index).
    SelectTab { tab: String },
    /// Approve or reject a pending ACP permission request.
    PermissionRespond {
        request_id: String,
        decision: PermissionDecision,
    },
    /// Open an agent-defined custom dialog registered via MCP.
    OpenDialog { dialog_id: String },
}

impl ActionSpec {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::TerminalInput { .. } => "terminal_input",
            Self::OpenTab { .. } => "open_tab",
            Self::RunCommand { .. } => "run_command",
            Self::AgentTask { .. } => "agent_task",
            Self::Notify { .. } => "notify",
            Self::SelectTab { .. } => "select_tab",
            Self::PermissionRespond { .. } => "permission_respond",
            Self::OpenDialog { .. } => "open_dialog",
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let limit = |field: &str, s: &str, max: usize| -> Result<(), String> {
            if s.chars().count() > max {
                Err(format!("{field} is too long (max {max} characters)"))
            } else {
                Ok(())
            }
        };
        match self {
            Self::TerminalInput { text, .. } => limit("text", text, 16_000),
            Self::OpenTab {
                title,
                agent,
                command,
                cwd,
            } => {
                if let Some(v) = title {
                    limit("title", v, 120)?;
                }
                if let Some(v) = agent {
                    limit("agent", v, 60)?;
                }
                if let Some(v) = command {
                    limit("command", v, 8000)?;
                }
                if let Some(v) = cwd {
                    limit("cwd", v, 500)?;
                }
                Ok(())
            }
            Self::RunCommand {
                title,
                command,
                cwd,
                ..
            } => {
                if title.trim().is_empty() {
                    return Err("run_command.title must not be empty".into());
                }
                limit("title", title, 120)?;
                if command.trim().is_empty() {
                    return Err("run_command.command must not be empty".into());
                }
                limit("command", command, 8000)?;
                if let Some(v) = cwd {
                    limit("cwd", v, 500)?;
                }
                Ok(())
            }
            Self::AgentTask {
                title,
                prompt,
                agent,
                cwd,
                base,
                ..
            } => {
                if title.trim().is_empty() {
                    return Err("agent_task.title must not be empty".into());
                }
                limit("title", title, 120)?;
                limit("prompt", prompt, 20_000)?;
                if let Some(v) = agent {
                    limit("agent", v, 60)?;
                }
                if let Some(v) = cwd {
                    limit("cwd", v, 500)?;
                }
                if let Some(v) = base {
                    limit("base", v, 200)?;
                }
                Ok(())
            }
            Self::Notify { message, .. } => {
                if message.trim().is_empty() {
                    return Err("notify.message must not be empty".into());
                }
                limit("message", message, 500)
            }
            Self::SelectTab { tab } => {
                if tab.trim().is_empty() {
                    return Err("select_tab.tab must not be empty".into());
                }
                limit("tab", tab, 120)
            }
            Self::PermissionRespond { request_id, .. } => {
                if request_id.trim().is_empty() {
                    return Err("permission_respond.request_id must not be empty".into());
                }
                limit("request_id", request_id, 80)
            }
            Self::OpenDialog { dialog_id } => {
                if dialog_id.trim().is_empty() {
                    return Err("open_dialog.dialog_id must not be empty".into());
                }
                limit("dialog_id", dialog_id, 120)
            }
        }
    }
}

/// Optional text input inside an agent-defined custom dialog.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CustomDialogField {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub default: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
}

/// One button in an agent-defined custom dialog. Its action runs with the
/// dialog's origin tab; `{{field_id}}` placeholders are substituted with the
/// current input values before execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomDialogButton {
    pub label: String,
    #[serde(default)]
    pub tone: Option<Tone>,
    pub action: ActionSpec,
    #[serde(default = "yes")]
    pub close: bool,
}

/// Agent-defined custom dialog (registered/opened via MCP).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomDialog {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub fields: Vec<CustomDialogField>,
    #[serde(default)]
    pub buttons: Vec<CustomDialogButton>,
    /// Task that registered this dialog (set by the app, not trusted from clients).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator_task_id: Option<String>,
    /// Workspace that owned the registering caller when the dialog was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_cwd: Option<String>,
}

impl CustomDialog {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("dialog id must not be empty".into());
        }
        if self.id.chars().count() > 80 {
            return Err("dialog id is too long (max 80 chars)".into());
        }
        if self.title.trim().is_empty() {
            return Err("dialog title must not be empty".into());
        }
        if self.title.chars().count() > 120 {
            return Err("dialog title is too long (max 120 chars)".into());
        }
        if self.body.chars().count() > 4000 {
            return Err("dialog body is too long (max 4000 chars)".into());
        }
        if self.fields.len() > 8 {
            return Err("dialog supports at most 8 fields".into());
        }
        let mut ids = std::collections::HashSet::new();
        for f in &self.fields {
            let id = f.id.trim();
            if id.is_empty() {
                return Err("dialog field id must not be empty".into());
            }
            if !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(format!("dialog field id '{id}' must be alphanumeric/_/-"));
            }
            if !ids.insert(id.to_string()) {
                return Err(format!("duplicate dialog field id '{id}'"));
            }
            if f.label.chars().count() > 80 {
                return Err("dialog field label is too long (max 80 chars)".into());
            }
            if f.default.chars().count() > 500 {
                return Err("dialog field default is too long (max 500 chars)".into());
            }
        }
        if self.buttons.is_empty() {
            return Err("dialog needs at least one button".into());
        }
        if self.buttons.len() > 8 {
            return Err("dialog supports at most 8 buttons".into());
        }
        for b in &self.buttons {
            if b.label.trim().is_empty() {
                return Err("dialog button label must not be empty".into());
            }
            if b.label.chars().count() > 40 {
                return Err("dialog button label is too long (max 40 chars)".into());
            }
            if matches!(b.action, ActionSpec::PermissionRespond { .. }) {
                return Err(
                    "custom dialog buttons cannot use permission_respond; ask the user directly"
                        .into(),
                );
            }
            b.action.validate()?;
        }
        if let Some(v) = &self.creator_task_id
            && v.chars().count() > 120
        {
            return Err("dialog creator_task_id is too long (max 120 chars)".into());
        }
        if let Some(v) = &self.workspace_cwd
            && v.chars().count() > 500
        {
            return Err("dialog workspace_cwd is too long (max 500 chars)".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListItem {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyValuePair {
    pub key: String,
    pub value: String,
}

/// The payload of a widget. `kind` discriminates the variants in JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WidgetBody {
    /// Markdown-lite text: `#`/`##` headings, `-` bullets, `**bold**`, `` `code` ``.
    Text { text: String },
    /// Bullet list with optional detail lines and badges.
    List { items: Vec<ListItem> },
    /// Compact table; falls back to key/value rows when the panel is narrow.
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    /// Key/value pairs.
    KeyValue { pairs: Vec<KeyValuePair> },
    /// Progress bar, `value` between 0 and 100.
    Progress {
        value: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        detail: Option<String>,
        #[serde(default)]
        tone: Option<Tone>,
    },
    /// Clickable buttons that execute [`ActionSpec`]s.
    Actions { buttons: Vec<Button> },
    /// System widget: live task list from the orchestrator.
    Tasks,
    /// System widget: recent activity feed.
    Activity {
        #[serde(default)]
        limit: Option<usize>,
    },
    /// System widget: information about the current tab.
    WorkspaceInfo,
    /// Horizontal rule.
    Divider,
}

impl WidgetBody {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::List { .. } => "list",
            Self::Table { .. } => "table",
            Self::KeyValue { .. } => "key_value",
            Self::Progress { .. } => "progress",
            Self::Actions { .. } => "actions",
            Self::Tasks => "tasks",
            Self::Activity { .. } => "activity",
            Self::WorkspaceInfo => "workspace_info",
            Self::Divider => "divider",
        }
    }

    pub fn is_system(&self) -> bool {
        matches!(
            self,
            Self::Tasks | Self::Activity { .. } | Self::WorkspaceInfo
        )
    }

    pub fn normalize(&mut self, gen_action_id: &mut dyn FnMut() -> String) -> Result<(), String> {
        let text_limit = |field: &str, s: &str, max: usize| -> Result<(), String> {
            if s.chars().count() > max {
                Err(format!("{field} is too long (max {max} characters)"))
            } else {
                Ok(())
            }
        };
        match self {
            Self::Text { text } => text_limit("text", text, 50_000),
            Self::List { items } => {
                if items.len() > 100 {
                    return Err("list supports at most 100 items".into());
                }
                for item in items {
                    if item.label.trim().is_empty() {
                        return Err("list item label must not be empty".into());
                    }
                    text_limit("label", &item.label, 300)?;
                    if let Some(v) = &item.detail {
                        text_limit("detail", v, 1000)?;
                    }
                    if let Some(v) = &item.badge {
                        text_limit("badge", v, 40)?;
                    }
                }
                Ok(())
            }
            Self::Table { columns, rows } => {
                if columns.is_empty() || columns.len() > 8 {
                    return Err("table needs between 1 and 8 columns".into());
                }
                for c in columns.iter() {
                    text_limit("column", c, 80)?;
                }
                if rows.len() > 100 {
                    return Err("table supports at most 100 rows".into());
                }
                for (i, row) in rows.iter().enumerate() {
                    if row.len() != columns.len() {
                        return Err(format!(
                            "table row {} has {} cells but there are {} columns",
                            i + 1,
                            row.len(),
                            columns.len()
                        ));
                    }
                    for cell in row {
                        text_limit("cell", cell, 300)?;
                    }
                }
                Ok(())
            }
            Self::KeyValue { pairs } => {
                if pairs.len() > 100 {
                    return Err("key_value supports at most 100 pairs".into());
                }
                for p in pairs {
                    if p.key.trim().is_empty() {
                        return Err("key_value key must not be empty".into());
                    }
                    text_limit("key", &p.key, 80)?;
                    text_limit("value", &p.value, 2000)?;
                }
                Ok(())
            }
            Self::Progress {
                value,
                label,
                detail,
                ..
            } => {
                if !value.is_finite() {
                    return Err("progress value must be a finite number".into());
                }
                *value = value.clamp(0.0, 100.0);
                if let Some(v) = label {
                    text_limit("label", v, 120)?;
                }
                if let Some(v) = detail {
                    text_limit("detail", v, 500)?;
                }
                Ok(())
            }
            Self::Actions { buttons } => {
                if buttons.len() > 16 {
                    return Err("actions supports at most 16 buttons".into());
                }
                for b in buttons.iter_mut() {
                    if b.label.trim().is_empty() {
                        return Err("button label must not be empty".into());
                    }
                    text_limit("label", &b.label, 80)?;
                    if let Some(d) = &b.description {
                        text_limit("description", d, 240)?;
                    }
                    b.action.validate()?;
                    match &b.id {
                        Some(id) => {
                            if !is_valid_id(id) {
                                return Err(format!(
                                    "invalid action id '{id}': use 1-64 chars of A-Z a-z 0-9 _ - . :"
                                ));
                            }
                        }
                        None => b.id = Some(gen_action_id()),
                    }
                }
                Ok(())
            }
            Self::Activity { limit } => {
                if let Some(n) = limit {
                    *n = (*n).clamp(1, 100);
                }
                Ok(())
            }
            Self::Tasks | Self::WorkspaceInfo | Self::Divider => Ok(()),
        }
    }

    /// All action ids carried by this widget (only `actions` has any).
    pub fn action_ids(&self) -> Vec<String> {
        match self {
            Self::Actions { buttons } => buttons.iter().filter_map(|b| b.id.clone()).collect(),
            _ => Vec::new(),
        }
    }
}

/// A widget placed in a sidebar panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Widget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(flatten)]
    pub body: WidgetBody,
}

impl Widget {
    pub fn text(title: &str, text: &str) -> Self {
        Self {
            id: None,
            title: Some(title.to_string()),
            subtitle: None,
            body: WidgetBody::Text {
                text: text.to_string(),
            },
        }
    }

    pub fn actions(title: &str, buttons: Vec<Button>) -> Self {
        Self {
            id: None,
            title: Some(title.to_string()),
            subtitle: None,
            body: WidgetBody::Actions { buttons },
        }
    }

    pub fn system(body: WidgetBody, title: Option<&str>) -> Self {
        Self {
            id: None,
            title: title.map(str::to_string),
            subtitle: None,
            body,
        }
    }

    /// Validate the widget and assign missing ids.
    pub fn normalize(
        &mut self,
        gen_widget_id: &mut dyn FnMut() -> String,
        gen_action_id: &mut dyn FnMut() -> String,
    ) -> Result<(), String> {
        match &self.id {
            Some(id) => {
                if !is_valid_id(id) {
                    return Err(format!(
                        "invalid widget id '{id}': use 1-64 chars of A-Z a-z 0-9 _ - . :"
                    ));
                }
            }
            None => self.id = Some(gen_widget_id()),
        }
        if let Some(t) = &self.title
            && t.chars().count() > 120
        {
            return Err("widget title is too long (max 120 characters)".into());
        }
        if let Some(s) = &self.subtitle
            && s.chars().count() > 240
        {
            return Err("widget subtitle is too long (max 240 characters)".into());
        }
        self.body.normalize(gen_action_id)
    }
}

impl WidgetBody {
    /// Merge an update patch body into an existing widget body. The patch must
    /// have the same `kind` as the existing body.
    pub fn merge_patch(&mut self, patch: WidgetBody) -> Result<(), String> {
        let (old_kind, new_kind) = (self.kind_name(), patch.kind_name());
        if old_kind != new_kind {
            return Err(format!(
                "cannot change widget kind from '{old_kind}' to '{new_kind}'; remove and re-add the widget instead"
            ));
        }
        *self = patch;
        Ok(())
    }
}

/// A sidebar panel: a title and a list of widgets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Panel {
    pub title: String,
    #[serde(default, skip_serializing)]
    pub scroll: u16,
    pub widgets: Vec<Widget>,
}

impl Panel {
    pub fn new(title: &str) -> Self {
        Self {
            title: title.to_string(),
            scroll: 0,
            widgets: Vec::new(),
        }
    }

    pub fn find_widget(&self, id: &str) -> Option<&Widget> {
        self.widgets.iter().find(|w| w.id.as_deref() == Some(id))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabSpec {
    #[serde(default)]
    pub title: Option<String>,
    /// Shell command line, run through the user's shell.
    #[serde(default)]
    pub command: Option<String>,
    /// Agent preset name; mutually exclusive with `command`.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// Reasoning / thinking effort level passed to supported agent CLIs.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum EffortLevel {
    #[default]
    Default,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl EffortLevel {
    pub const ALL: [Self; 6] = [
        Self::Default,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "" | "default" | "auto" => Some(Self::Default),
            "low" | "l" => Some(Self::Low),
            "medium" | "med" | "m" => Some(Self::Medium),
            "high" | "h" => Some(Self::High),
            "xhigh" | "x_high" | "extra_high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::Low,
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::XHigh,
            Self::XHigh => Self::Max,
            Self::Max => Self::Default,
        }
    }
}

/// Assigned task & role for an agent inside an Orchestration workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentAssignment {
    Lead,
    #[default]
    Implementation,
    Research,
    Planning,
    Test,
    Review,
    Custom {
        title: String,
        instructions: String,
    },
}

impl AgentAssignment {
    pub fn built_in_presets() -> Vec<Self> {
        vec![
            Self::Lead,
            Self::Implementation,
            Self::Research,
            Self::Planning,
            Self::Test,
            Self::Review,
        ]
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Lead => "Lead / Manager",
            Self::Implementation => "Implementation",
            Self::Research => "Research",
            Self::Planning => "Planning",
            Self::Test => "Test",
            Self::Review => "Review",
            Self::Custom { title, .. } => title.as_str(),
        }
    }

    pub fn short_description(&self) -> &str {
        match self {
            Self::Lead => "Coordinate teammates via MCP, delegate tasks, review diffs & integrate",
            Self::Implementation => "Build features & modify code in an isolated worktree",
            Self::Research => "Explore codebase/docs, map architecture & report findings",
            Self::Planning => "Design architecture, break down milestones & file-level specs",
            Self::Test => "Write unit/integration tests, reproduce bugs & verify edge cases",
            Self::Review => "Audit diffs for bugs, regressions, security & performance",
            Self::Custom { instructions, .. } => instructions.as_str(),
        }
    }

    pub fn instructions(&self) -> &str {
        match self {
            Self::Lead => {
                "Your assigned role is **Lead / Manager** (optional coordinator). Break down the orchestration goal, coordinate teammate agents through Konsol MCP (`task_list`, `task_send`, `delegate_task`, `task_wait`, `orchestration_start_agent`, `message_send`, `message_inbox`), inspect their work with `git_diff`, and synthesize or merge (`worktree_merge`) verified results cleanly. Use `orchestration_start_agent` to start any stopped or not-yet-started roster specialist when needed. Avoid duplicating work already assigned to specialists."
            }
            Self::Implementation => {
                "Your assigned role is **Implementation**. Implement the requested feature or changes cleanly in your workspace/worktree, follow existing codebase patterns, run relevant tests/checks, and report a structured summary via task_complete."
            }
            Self::Research => {
                "Your assigned role is **Research** (read-only). Explore the codebase, dependencies, and architecture thoroughly without modifying production files, then report clear findings, file references, and recommendations."
            }
            Self::Planning => {
                "Your assigned role is **Planning**. Analyze the objective and produce a concrete, step-by-step engineering plan covering affected files, interfaces, edge cases, risks, and verification criteria."
            }
            Self::Test => {
                "Your assigned role is **Test**. Design and implement thorough unit/integration tests, reproduce edge cases or regressions, verify everything passes, and report test coverage and failures clearly."
            }
            Self::Review => {
                "Your assigned role is **Review** (read-only). Inspect recent diffs and changes with git_diff, check for correctness, edge cases, regressions, security, and maintainability, and deliver actionable review feedback."
            }
            Self::Custom { instructions, .. } => instructions.as_str(),
        }
    }

    pub fn default_worktree(&self) -> bool {
        matches!(self, Self::Implementation | Self::Test)
    }

    pub fn to_task_role(&self) -> TaskRole {
        if self.is_lead_like() {
            return TaskRole::Integrator;
        }
        match self {
            Self::Lead => TaskRole::Integrator,
            Self::Implementation | Self::Test => TaskRole::Implementer,
            Self::Research | Self::Planning => TaskRole::Explorer,
            Self::Review => TaskRole::Reviewer,
            Self::Custom { .. } => TaskRole::Implementer,
        }
    }

    /// True for the built-in Lead / Manager role and custom roles whose title
    /// is explicitly Lead/Manager (case-insensitive).
    pub fn is_lead_like(&self) -> bool {
        match self {
            Self::Lead => true,
            Self::Custom { title, .. } => {
                let low = title.trim().to_ascii_lowercase();
                matches!(
                    low.as_str(),
                    "lead" | "manager" | "lead/manager" | "lead / manager" | "lead-manager"
                )
            }
            _ => false,
        }
    }

    pub fn tone(&self) -> Tone {
        match self {
            Self::Lead => Tone::Warning,
            Self::Implementation => Tone::Accent,
            Self::Research => Tone::Info,
            Self::Planning => Tone::Warning,
            Self::Test => Tone::Success,
            Self::Review => Tone::Neutral,
            Self::Custom { .. } => Tone::Accent,
        }
    }
}

/// Scope for a customizable Action Ribbon (toolbar) button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarScope {
    #[default]
    Global,
    Project,
}

impl ToolbarScope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "universal" | "all" => Some(Self::Global),
            "project" | "dir" | "directory" | "workspace" => Some(Self::Project),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }
}

/// Named icons for Action Ribbon buttons. Plain Unicode and emoji only, so they
/// need no special font.
pub const TOOLBAR_ICONS: &[(&str, &str)] = &[
    ("run", "▶"),
    ("stop", "■"),
    ("restart", "↻"),
    ("build", "⚒"),
    ("test", "✓"),
    ("debug", "◉"),
    ("settings", "⚙"),
    ("search", "⌕"),
    ("edit", "✎"),
    ("format", "≡"),
    ("clean", "✂"),
    ("delete", "✗"),
    ("add", "✚"),
    ("file", "▤"),
    ("folder", "▣"),
    ("terminal", "❯"),
    ("database", "⛁"),
    ("package", "⬢"),
    ("deploy", "☁"),
    ("branch", "⎇"),
    ("commit", "◆"),
    ("push", "⇡"),
    ("pull", "⇣"),
    ("sync", "⇄"),
    ("home", "⌂"),
    ("chat", "✉"),
    ("star", "★"),
    ("warning", "⚠"),
    ("rocket", "🚀"),
    ("bug", "🐛"),
    ("lab", "🧪"),
    ("docker", "🐳"),
    ("wrench", "🔧"),
    ("key", "🔑"),
    ("web", "🌐"),
    ("chart", "📊"),
    ("robot", "🤖"),
    ("docs", "📖"),
];

/// Replace an icon name such as `branch` by its glyph; other text is kept.
pub fn resolve_toolbar_icon(icon: &str) -> &str {
    let name = icon.trim();
    TOOLBAR_ICONS
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map_or(icon, |(_, glyph)| glyph)
}

/// One customizable button displayed in the Action Ribbon between the top tab bar
/// and the main workspace area. Supports single-line glyphs (`icon.len() <= 1`)
/// and multi-line TUI ASCII/Unicode art icons (`icon.len() >= 2`, rendered as
/// 3-line mini-TUI tiles).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolbarButton {
    #[serde(default)]
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub icon: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub tone: Tone,
    /// Render the icon glyph/art without the text label (plain icon button).
    #[serde(default, skip_serializing_if = "is_false")]
    pub icon_only: bool,
    pub action: ActionSpec,
}

impl ToolbarButton {
    pub fn is_multiline(&self) -> bool {
        self.icon.len() >= 2
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.icon_only && self.icon.iter().all(|line| line.trim().is_empty()) {
            return Err("icon-only toolbar button needs an icon glyph".to_string());
        }
        if self.label.trim().is_empty() {
            return Err("toolbar button label must not be empty".to_string());
        }
        if self.label.chars().count() > 32 {
            return Err("toolbar button label is too long (max 32 chars)".to_string());
        }
        if self.icon.len() > 2 {
            return Err(
                "toolbar button icon supports at most 2 art lines above the label".to_string(),
            );
        }
        for line in &self.icon {
            if line.chars().count() > 20 {
                return Err("toolbar icon line is too wide (max 20 chars)".to_string());
            }
        }
        Ok(())
    }
}

/// A saved project directory shown under `Projects` in the left sidebar.
/// Persisted universally under `~/.konsol/projects/<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    /// Canonical filesystem path of the project directory.
    pub path: String,
    #[serde(default)]
    pub last_opened_epoch_secs: i64,
    /// When true, hidden from the left sidebar's recent 4 list (still accessible via `≡ List`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// Per-project customizable Action Ribbon buttons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toolbar: Vec<ToolbarButton>,
    /// Runs in each new worktree before its agent starts. Only the user sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_command: Option<String>,
}

/// Transport type for a saved Remote connection in the left sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteKind {
    #[default]
    Ssh,
    Sftp,
}

impl RemoteKind {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "ssh" => Some(Self::Ssh),
            "sftp" => Some(Self::Sftp),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Sftp => "sftp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ssh => "SSH",
            Self::Sftp => "SFTP",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Ssh => Self::Sftp,
            Self::Sftp => Self::Ssh,
        }
    }
}

/// A saved Remote SSH/SFTP connection shown under Remote in the left sidebar.
/// Persisted under `~/.konsol/remotes/<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteConnection {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: RemoteKind,
    pub host: String,
    #[serde(default = "default_remote_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Optional SSH identity file passed via `-i`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
}

fn default_remote_port() -> u16 {
    22
}

impl RemoteConnection {
    pub fn destination(&self) -> String {
        let raw_host = self.host.trim();
        // sftp parses `host:path` on ':', so IPv6 literals must be bracketed.
        // ssh rejects brackets around an IPv6 literal, so strip them there.
        let host = match self.kind {
            RemoteKind::Ssh => raw_host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(raw_host)
                .to_string(),
            RemoteKind::Sftp => {
                if raw_host.contains(':') && !raw_host.starts_with('[') {
                    format!("[{raw_host}]")
                } else {
                    raw_host.to_string()
                }
            }
        };
        match self
            .user
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            Some(user) => format!("{user}@{host}"),
            None => host,
        }
    }
}

/// Named accent presets for Konsol's UI chrome (borders, focus, highlights).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeAccentPreset {
    Blue,
    Cyan,
    Green,
    Orange,
    Purple,
    Rose,
    Amber,
    Mono,
}

impl ThemeAccentPreset {
    pub const ALL: &'static [Self] = &[
        Self::Blue,
        Self::Cyan,
        Self::Green,
        Self::Orange,
        Self::Purple,
        Self::Rose,
        Self::Amber,
        Self::Mono,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Cyan => "cyan",
            Self::Green => "green",
            Self::Orange => "orange",
            Self::Purple => "purple",
            Self::Rose => "rose",
            Self::Amber => "amber",
            Self::Mono => "mono",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Blue => "Blue (Default)",
            Self::Cyan => "Cyan",
            Self::Green => "Green",
            Self::Orange => "Orange",
            Self::Purple => "Purple",
            Self::Rose => "Rose",
            Self::Amber => "Amber",
            Self::Mono => "Monochrome",
        }
    }

    pub fn rgb(self) -> (u8, u8, u8) {
        match self {
            Self::Blue => (122, 162, 247),
            Self::Cyan => (86, 212, 221),
            Self::Green => (115, 218, 140),
            Self::Orange => (246, 157, 80),
            Self::Purple => (186, 148, 255),
            Self::Rose => (244, 118, 148),
            Self::Amber => (242, 208, 107),
            Self::Mono => (196, 206, 222),
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "blue" | "default" => Some(Self::Blue),
            "cyan" | "teal" => Some(Self::Cyan),
            "green" => Some(Self::Green),
            "orange" => Some(Self::Orange),
            "purple" | "violet" => Some(Self::Purple),
            "rose" | "pink" | "red" => Some(Self::Rose),
            "amber" | "yellow" => Some(Self::Amber),
            "mono" | "monochrome" | "gray" | "grey" | "white" => Some(Self::Mono),
            _ => None,
        }
    }
}

/// Parse a `#RRGGBB` or `RRGGBB` hex color string into `(r, g, b)`.
pub fn parse_hex_rgb(raw: &str) -> Option<(u8, u8, u8)> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

/// Resolve either a preset name (`"cyan"`) or a `#RRGGBB` hex string into RGB,
/// falling back to the default Blue accent when invalid.
pub fn resolve_accent_rgb(spec: &str) -> (u8, u8, u8) {
    if let Some(preset) = ThemeAccentPreset::parse(spec) {
        return preset.rgb();
    }
    parse_hex_rgb(spec).unwrap_or_else(|| ThemeAccentPreset::Blue.rgb())
}

/// User-selectable color for an agent inside an Orchestration and its Agent Comms stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentColor {
    #[default]
    Auto,
    Cyan,
    Blue,
    Green,
    Yellow,
    Orange,
    Magenta,
    Red,
    Purple,
    Teal,
    White,
    /// Any other color, chosen in the color picker.
    Custom(u8, u8, u8),
}

impl AgentColor {
    pub const ALL: &'static [Self] = &[
        Self::Auto,
        Self::Cyan,
        Self::Blue,
        Self::Green,
        Self::Yellow,
        Self::Orange,
        Self::Magenta,
        Self::Red,
        Self::Purple,
        Self::Teal,
        Self::White,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cyan => "cyan",
            Self::Blue => "blue",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Orange => "orange",
            Self::Magenta => "magenta",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Teal => "teal",
            Self::White => "white",
            Self::Custom(..) => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Cyan => "Cyan",
            Self::Blue => "Blue",
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Orange => "Orange",
            Self::Magenta => "Magenta",
            Self::Red => "Red",
            Self::Purple => "Purple",
            Self::Teal => "Teal",
            Self::White => "White",
            Self::Custom(..) => "Custom",
        }
    }

    /// Brand-aligned default color for known coding-agent presets.
    pub fn default_for_agent(agent: &str) -> Self {
        match agent.trim().to_ascii_lowercase().as_str() {
            "claude" => Self::Orange,
            "antigravity" | "agy" => Self::Purple,
            "codex" => Self::Cyan,
            "opencode" => Self::Green,
            _ => Self::Auto,
        }
    }

    /// Resolve `Auto` to the agent's default color (if any), keeping explicit overrides intact.
    pub fn resolve_for(self, agent: &str) -> Self {
        if self == Self::Auto {
            Self::default_for_agent(agent)
        } else {
            self
        }
    }

    /// Vivid, readable dark-theme RGB tuple for custom agent colors (`None` for `Auto`).
    pub fn rgb(self) -> Option<(u8, u8, u8)> {
        match self {
            Self::Auto => None,
            Self::Cyan => Some((86, 212, 221)),
            Self::Blue => Some((108, 168, 255)),
            Self::Green => Some((115, 218, 140)),
            Self::Yellow => Some((242, 208, 107)),
            Self::Orange => Some((246, 157, 80)),
            Self::Magenta => Some((236, 128, 216)),
            Self::Red => Some((244, 118, 124)),
            Self::Purple => Some((186, 148, 255)),
            Self::Teal => Some((78, 205, 180)),
            Self::White => Some((236, 240, 248)),
            Self::Custom(r, g, b) => Some((r, g, b)),
        }
    }
}

fn default_orch_runtime() -> RuntimeKind {
    RuntimeKind::Pty
}

/// One configured or active agent slot inside an [`Orchestration`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrchestrationAgent {
    pub id: String,
    pub agent: String,
    #[serde(default)]
    pub assignment: AgentAssignment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: EffortLevel,
    #[serde(default)]
    pub worktree: bool,
    #[serde(default = "default_orch_runtime")]
    pub runtime: RuntimeKind,
    #[serde(default)]
    pub color: AgentColor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub added_at: String,
}

/// How an Orchestration room works.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationMode {
    /// Every roster member is started independently (classic behavior).
    #[default]
    Parallel,
    /// Lead-driven autonomous delegation: Start launches only the Lead agent,
    /// which splits the goal and spawns child agents dynamically with
    /// `delegate_task`. Other roster members act as optional specialists.
    LeadDriven,
}

impl OrchestrationMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Parallel => "Parallel",
            Self::LeadDriven => "Lead-driven",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parallel => "parallel",
            Self::LeadDriven => "lead_driven",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Parallel => Self::LeadDriven,
            Self::LeadDriven => Self::Parallel,
        }
    }
}

fn default_orch_run_number() -> u32 {
    1
}

/// Persisted summary of one completed/advanced run of a persistent-team room.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrchestrationRunRecord {
    pub run_number: u32,
    #[serde(default)]
    pub goal: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default)]
    pub finished_at: String,
}

/// A dedicated multi-agent Orchestration workspace (room/mission) with its own
/// dashboard screen, live statistics, and configurable agent roster.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Orchestration {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Persistent team run counter: Run #1 is the initial goal; every
    /// "+ Next Goal" advances it while keeping the same roster.
    #[serde(default = "default_orch_run_number")]
    pub run_number: u32,
    /// Queued next goals (Backlog/Queue) for this room.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backlog: Vec<String>,
    /// Persisted run history (latest 20), including previous-run summaries
    /// used as handoff continuity for Fresh next-run launches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_history: Vec<OrchestrationRunRecord>,
    pub cwd: String,
    pub created_at: String,
    #[serde(default)]
    pub created_epoch_secs: i64,
    #[serde(default)]
    pub agents: Vec<OrchestrationAgent>,
    /// Work style of the room (`parallel` by default, `lead_driven` for the
    /// Lead-driven autonomous workflow).
    #[serde(default)]
    pub mode: OrchestrationMode,
}

/// Role of an orchestrated agent task; determines default permissions and
/// guidance injected into the task context.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskRole {
    Explorer,
    Implementer,
    Reviewer,
    Integrator,
}

impl TaskRole {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "explorer" | "researcher" | "research" => Some(Self::Explorer),
            "implementer" | "coder" | "worker" | "developer" => Some(Self::Implementer),
            "reviewer" | "verifier" | "review" | "qa" => Some(Self::Reviewer),
            "integrator" | "merger" | "merge" => Some(Self::Integrator),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explorer => "explorer",
            Self::Implementer => "implementer",
            Self::Reviewer => "reviewer",
            Self::Integrator => "integrator",
        }
    }

    pub fn default_permission_policy(self) -> PermissionPolicy {
        match self {
            Self::Explorer | Self::Reviewer => PermissionPolicy::ReadOnly,
            Self::Implementer => PermissionPolicy::AutoInWorktree,
            // Lead/Integrator must be able to delegate worktree-bound
            // implementation to children without clamping them down to AskUser.
            Self::Integrator => PermissionPolicy::AutoInWorktree,
        }
    }
}

/// How Konsol handles ACP permission requests for a task.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPolicy {
    /// Automatically allow read-only actions and mutations inside the task's
    /// worktree/scope; ask the user for everything else.
    #[default]
    AutoInWorktree,
    /// Allow all permission requests automatically.
    AutoAll,
    /// Prompt the user for every permission request.
    AskUser,
    /// Allow read-only operations and reject mutating/write operations.
    ReadOnly,
}

impl PermissionPolicy {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "auto_in_worktree" | "worktree" => Some(Self::AutoInWorktree),
            "auto_all" | "allow_all" | "auto" => Some(Self::AutoAll),
            "ask_user" | "ask" | "manual" => Some(Self::AskUser),
            "read_only" | "readonly" | "ro" => Some(Self::ReadOnly),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutoInWorktree => "auto_in_worktree",
            Self::AutoAll => "auto_all",
            Self::AskUser => "ask_user",
            Self::ReadOnly => "read_only",
        }
    }

    /// Privilege ordering (higher = more permissive). Children spawned by a
    /// task may never exceed their parent's effective policy.
    pub fn privilege_rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::AskUser => 1,
            Self::AutoInWorktree => 2,
            Self::AutoAll => 3,
        }
    }

    /// Clamp this requested policy to a ceiling policy.
    pub fn clamp_to(self, ceiling: Self) -> Self {
        if self.privilege_rank() > ceiling.privilege_rank() {
            ceiling
        } else {
            self
        }
    }
}

/// Runtime driver backing an agent task.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
    /// Use ACP when the agent preset has an available ACP adapter; otherwise PTY.
    #[default]
    Auto,
    /// Traditional interactive PTY terminal.
    Pty,
    /// Structured Agent Client Protocol (JSON-RPC over stdio).
    Acp,
}

impl RuntimeKind {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "pty" | "terminal" => Some(Self::Pty),
            "acp" => Some(Self::Acp),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Pty => "pty",
            Self::Acp => "acp",
        }
    }
}

/// Optional file/path scope contract for a task.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TaskScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readonly: Vec<String>,
}

impl TaskScope {
    pub fn is_empty(&self) -> bool {
        self.writable.is_empty() && self.readonly.is_empty()
    }
}

/// Structured handoff reported by a worker via `task_complete`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskCompletion {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub followups: Vec<String>,
    pub completed_at: String,
}

/// Outcome of running a task's verification gate (`verify_cmd`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationResult {
    pub command: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub output: String,
    pub attempts: u32,
    pub ran_at: String,
}

/// User/policy decision for a pending ACP permission request.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    AllowOnce,
    AllowAlways,
    Reject,
}

impl PermissionDecision {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "allow" | "allow_once" | "once" | "approve" | "yes" => Some(Self::AllowOnce),
            "allow_always" | "always" => Some(Self::AllowAlways),
            "reject" | "deny" | "no" | "cancel" => Some(Self::Reject),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowAlways => "allow_always",
            Self::Reject => "reject",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionStatus {
    Pending,
    Approved,
    AutoApproved,
    Rejected,
    Cancelled,
}

impl PermissionStatus {
    pub fn is_pending(self) -> bool {
        self == Self::Pending
    }
}

/// A single option advertised by an ACP agent in `session/request_permission`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// A tracked permission request emitted by an ACP agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionRequestRecord {
    pub id: String,
    pub task_id: Option<String>,
    pub tab_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Rough classification: "read", "write", "execute", "other".
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<PermissionOption>,
    pub status: PermissionStatus,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
}

/// Kind of structured entry rendered in an ACP tab's center transcript.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptKind {
    Prompt,
    Thought,
    Message,
    ToolCall,
    ToolResult,
    Permission,
    System,
    Error,
}

/// One structured item in an ACP session transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub at: String,
    pub kind: TranscriptKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text: String,
    pub tone: Tone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TaskSpec {
    pub title: String,
    #[serde(default)]
    pub prompt: Option<String>,
    /// Agent preset name. Defaults to the configured default agent when a
    /// prompt is given.
    #[serde(default)]
    pub agent: Option<String>,
    /// Raw shell command instead of an agent. Mutually exclusive with `prompt`.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// Create an isolated git worktree for this task.
    #[serde(default)]
    pub worktree: bool,
    /// Base ref for the worktree (defaults to HEAD).
    #[serde(default)]
    pub base: Option<String>,
    /// Switch to the task's tab once it is running.
    #[serde(default)]
    pub activate: Option<bool>,
    /// Parent task id (or "orchestrator") for delegated child tasks. When the
    /// child reaches a terminal status, a result message is posted to the
    /// parent's inbox.
    #[serde(default)]
    pub parent: Option<String>,
    /// Role profile (explorer, implementer, reviewer, integrator).
    #[serde(default)]
    pub role: Option<TaskRole>,
    /// Optional file/path scope contract.
    #[serde(default)]
    pub scope: Option<TaskScope>,
    /// Task ids or titles that must finish (`done`) before this task starts.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Verification shell command run automatically before marking the task done.
    #[serde(default)]
    pub verify_cmd: Option<String>,
    /// Maximum automatic retry prompts sent back to the agent if `verify_cmd` fails.
    #[serde(default)]
    pub max_verify_retries: Option<u32>,
    /// Permission policy for ACP sessions.
    #[serde(default)]
    pub permission_policy: Option<PermissionPolicy>,
    /// Runtime backend preference: auto, pty or acp.
    #[serde(default)]
    pub runtime: Option<RuntimeKind>,
    /// Optional model identifier passed to the agent CLI (e.g. `claude-opus-4-6`).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional reasoning/thinking effort level (`low`, `medium`, `high`, `max`).
    #[serde(default)]
    pub effort: EffortLevel,
    /// Optional parent orchestration workspace id (`orch-1:oa-2`).
    #[serde(default)]
    pub orchestration_id: Option<String>,
    /// Optional previous ACP session id to resume via `session/load`.
    #[serde(default)]
    pub resume_session_id: Option<String>,
}

/// Typed helper for binding a `Task` to an `Orchestration` member slot while
/// remaining wire-compatible with `"<orch_id>:<agent_id>"` strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrchestrationBinding {
    pub orch_id: String,
    pub agent_id: String,
}

impl OrchestrationBinding {
    pub fn parse(raw: &str) -> Option<Self> {
        let (orch_id, agent_id) = raw.split_once(':')?;
        if orch_id.is_empty() || agent_id.is_empty() {
            return None;
        }
        Some(Self {
            orch_id: orch_id.to_string(),
            agent_id: agent_id.to_string(),
        })
    }

    pub fn format_id(orch_id: &str, agent_id: &str) -> String {
        format!("{orch_id}:{agent_id}")
    }
}

/// How a follow-up prompt is delivered to a task's terminal.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    /// Deliver now when the terminal is idle, otherwise queue it.
    #[default]
    Auto,
    /// Type into the terminal immediately, even while the agent is busy.
    Steer,
    /// Always wait in the queue until the terminal becomes idle.
    Queue,
}

impl SendMode {
    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "steer" | "now" => Some(Self::Steer),
            "queue" | "queued" | "wait" => Some(Self::Queue),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Steer => "steer",
            Self::Queue => "queue",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Starting,
    Working,
    Waiting,
    Done,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Starting => "starting",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Queued => "○",
            Self::Starting => "◔",
            Self::Working => "●",
            Self::Waiting => "◐",
            Self::Done => "✓",
            Self::Failed => "✗",
            Self::Cancelled => "⊘",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            Self::Queued => Tone::Muted,
            Self::Starting => Tone::Info,
            Self::Working => Tone::Accent,
            Self::Waiting => Tone::Warning,
            Self::Done => Tone::Success,
            Self::Failed => Tone::Danger,
            Self::Cancelled => Tone::Muted,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }

    pub fn parse(input: &str) -> Option<Self> {
        match input.trim().to_ascii_lowercase().as_str() {
            "queued" => Some(Self::Queued),
            "starting" => Some(Self::Starting),
            "working" | "running" | "in_progress" => Some(Self::Working),
            "waiting" | "idle" | "blocked" => Some(Self::Waiting),
            "done" | "completed" | "complete" => Some(Self::Done),
            "failed" | "error" => Some(Self::Failed),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeRef {
    pub name: String,
    pub branch: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Commit SHA the worktree branch was created from, captured at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    /// Commit on the target branch that contains this work once merged. Lets
    /// dependents start correctly after the task branch itself was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_sha: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub id: String,
    pub name: String,
    pub branch: String,
    pub path: String,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Commit SHA the worktree branch was created from, captured at creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Parent task id when this task was delegated (lineage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Follow-up prompts waiting for the terminal to become idle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue: Vec<String>,
    /// Whether the automatic result message was already sent to the parent.
    #[serde(default, skip_serializing_if = "is_false")]
    pub parent_notified: bool,
    /// Whether the parent was already warned that this task is waiting for input.
    #[serde(default, skip_serializing_if = "is_false")]
    pub parent_needs_input_notified: bool,
    /// Informational wake-ups (inbox / child status). Unlike `queue` these are
    /// not new work: they never reopen a finished task or discard its report.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_notices: Vec<String>,
    /// Optional orchestration role (explorer, implementer, reviewer, integrator).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<TaskRole>,
    /// Optional file/path scope contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<TaskScope>,
    /// Task ids that must reach `done` before this task starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Verification shell command run automatically when the task completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_cmd: Option<String>,
    /// Maximum automatic verify-fix retries when `verify_cmd` fails.
    #[serde(default)]
    pub max_verify_retries: u32,
    /// Effective permission policy for ACP sessions.
    #[serde(default)]
    pub permission_policy: PermissionPolicy,
    /// Effective runtime backend (`pty` or `acp`).
    #[serde(default)]
    pub runtime: RuntimeKind,
    /// ACP session id when backed by an ACP agent (used for `session/load`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_session_id: Option<String>,
    /// Structured completion report submitted via `task_complete`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<TaskCompletion>,
    /// Latest verification gate result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationResult>,
    /// True while an asynchronous `verify_cmd` gate is currently running.
    #[serde(default, skip_serializing_if = "is_false")]
    pub verifying: bool,
    /// Monotonic epoch identifying the active verification run; stale results
    /// from older runs/turns are ignored.
    #[serde(default)]
    pub verify_epoch: u64,
    /// Deferred launch specification while the task is `queued` on `depends_on`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_spec: Option<TaskSpec>,
    /// Optional model identifier passed to the agent CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning/thinking effort level.
    #[serde(default)]
    pub effort: EffortLevel,
    /// Owning orchestration workspace id, if launched from an Orchestration screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub at: String,
    pub kind: String,
    pub message: String,
    pub tone: Tone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
}

/// A structured message passed between agents through the orchestration
/// mailbox. `to: "*"` is a broadcast readable by every task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: String,
    pub at: String,
    pub from: String,
    pub to: String,
    pub text: String,
    pub read: bool,
    /// Per-recipient read tracking so reading a broadcast message does not
    /// hide it from other teammates' `unread_only` inboxes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_by: Vec<String>,
}

impl AgentMessage {
    pub fn is_read_by(&self, reader: &str, is_broadcast: bool) -> bool {
        if is_broadcast {
            self.read_by.iter().any(|r| r == reader)
        } else {
            self.read || self.read_by.iter().any(|r| r == reader)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToastRecord {
    pub at: String,
    pub message: String,
    pub tone: Tone,
}

impl From<&str> for Tone {
    fn from(value: &str) -> Self {
        Tone::parse(value).unwrap_or(Tone::Neutral)
    }
}

/// Shorten a string for inline display inside widgets.
pub fn clamp_text(text: &str, max: usize) -> String {
    truncate_chars(text.replace('\n', " ").trim(), max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn widget_deserializes_flat_with_kind() {
        let mut widget: Widget = serde_json::from_value(json!({
            "title": "Run tests",
            "kind": "actions",
            "buttons": [
                {"label": "cargo test", "action": {"kind": "terminal_input", "text": "cargo test"}}
            ]
        }))
        .unwrap();
        let mut widget_n = 0;
        let mut action_n = 0;
        widget
            .normalize(
                &mut || {
                    widget_n += 1;
                    format!("w-{widget_n}")
                },
                &mut || {
                    action_n += 1;
                    format!("act-{action_n}")
                },
            )
            .unwrap();
        assert_eq!(widget.id.as_deref(), Some("w-1"));
        let ids = widget.body.action_ids();
        assert_eq!(ids, vec!["act-1".to_string()]);
        match &widget.body {
            WidgetBody::Actions { buttons } => assert!(buttons[0].action.validate().is_ok()),
            _ => panic!("wrong body"),
        }
        // submit defaults to true
        let parsed: WidgetBody = serde_json::from_value(json!({
            "kind": "actions",
            "buttons": [{"label": "x", "action": {"kind": "terminal_input", "text": "ls"}}]
        }))
        .unwrap();
        match parsed {
            WidgetBody::Actions { buttons } => match &buttons[0].action {
                ActionSpec::TerminalInput { submit, .. } => assert!(*submit),
                _ => panic!(),
            },
            _ => panic!(),
        }
    }

    #[test]
    fn table_rows_must_match_columns() {
        let mut body: WidgetBody = serde_json::from_value(json!({
            "kind": "table",
            "columns": ["a", "b"],
            "rows": [["only one"]]
        }))
        .unwrap();
        assert!(body.normalize(&mut || "act".into()).is_err());
    }

    #[test]
    fn tone_parsing_is_lenient() {
        assert_eq!(Tone::parse("SUCCESS"), Some(Tone::Success));
        assert_eq!(Tone::parse("red"), Some(Tone::Danger));
        assert_eq!(Tone::parse("???"), None);
    }

    #[test]
    fn task_status_roundtrip() {
        for s in [
            "queued",
            "starting",
            "working",
            "waiting",
            "done",
            "failed",
            "cancelled",
        ] {
            assert_eq!(TaskStatus::parse(s).unwrap().label(), s);
        }
    }

    #[test]
    fn role_policy_and_runtime_parsing() {
        assert_eq!(TaskRole::parse("researcher"), Some(TaskRole::Explorer));
        assert_eq!(
            TaskRole::Explorer.default_permission_policy(),
            PermissionPolicy::ReadOnly
        );
        assert_eq!(
            TaskRole::Implementer.default_permission_policy(),
            PermissionPolicy::AutoInWorktree
        );
        assert_eq!(
            PermissionPolicy::parse("ask_user"),
            Some(PermissionPolicy::AskUser)
        );
        assert_eq!(RuntimeKind::parse("acp"), Some(RuntimeKind::Acp));
        assert_eq!(
            PermissionDecision::parse("approve"),
            Some(PermissionDecision::AllowOnce)
        );
    }
}
