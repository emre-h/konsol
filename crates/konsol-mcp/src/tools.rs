//! Tool, resource and prompt definitions advertised over MCP.

use serde_json::{Value, json};

pub struct ToolDef {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub read_only: bool,
    pub destructive: bool,
}

impl ToolDef {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": {
                "title": self.title,
                "readOnlyHint": self.read_only,
                "destructiveHint": self.destructive,
                "idempotentHint": self.read_only,
                "openWorldHint": false
            }
        })
    }
}

fn obj(props: Value, required: &[&str]) -> Value {
    let mut schema = json!({"type": "object", "properties": props});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn tab_ref() -> Value {
    json!({
        "type": "string",
        "description": "Tab reference: tab id (e.g. 'tab-2'), exact title, or 1-based index. Defaults to the active tab."
    })
}

fn task_ref() -> Value {
    json!({
        "type": "string",
        "description": "Task reference: task id (e.g. 'task-1') or exact title."
    })
}

fn tone_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["neutral", "accent", "success", "warning", "danger", "info", "muted"],
        "description": "Semantic colour name."
    })
}

/// JSON schema for a single sidebar button (an action).
fn button_schema() -> Value {
    json!({
        "type": "object",
        "description": "A clickable button. When pressed, its `action` runs with this tab as context. The button's `id` (auto-assigned when omitted) is the action id accepted by action_invoke.",
        "properties": {
            "id": {"type": "string", "description": "Optional stable action id (letters, digits, _ - . :). Auto-generated when omitted."},
            "label": {"type": "string", "description": "Button text shown in the sidebar (max 80 chars)."},
            "description": {"type": "string", "description": "Optional dim helper line under the label."},
            "tone": tone_schema(),
            "action": action_schema()
        },
        "required": ["label", "action"]
    })
}

/// JSON schema for the declarative action attached to a button.
fn action_schema() -> Value {
    json!({
        "description": "What happens when the button is pressed.",
        "oneOf": [
            {
                "type": "object",
                "description": "Type text into this tab's terminal. Set submit=false to leave it unsubmitted.",
                "required": ["kind", "text"],
                "properties": {
                    "kind": {"const": "terminal_input"},
                    "text": {"type": "string", "description": "Text to type. Multi-line text uses bracketed paste when the program supports it."},
                    "submit": {"type": "boolean", "default": true, "description": "Append Enter after the text."}
                }
            },
            {
                "type": "object",
                "description": "Open a new tab running an agent preset (e.g. claude, opencode, codex, antigravity), a shell command line, or the default shell.",
                "required": ["kind"],
                "properties": {
                    "kind": {"const": "open_tab"},
                    "title": {"type": "string"},
                    "agent": {"type": "string", "description": "Agent preset name from the snapshot's agents list."},
                    "command": {"type": "string", "description": "Shell command line to run instead of an agent."},
                    "cwd": {"type": "string", "description": "Working directory (defaults to this tab's workspace)."}
                }
            },
            {
                "type": "object",
                "description": "Start a tracked shell-command task in a new tab.",
                "required": ["kind", "title", "command"],
                "properties": {
                    "kind": {"const": "run_command"},
                    "title": {"type": "string"},
                    "command": {"type": "string", "description": "Shell command line."},
                    "cwd": {"type": "string"},
                    "worktree": {"type": "boolean", "default": false, "description": "Run inside a fresh git worktree."},
                    "activate": {"type": "boolean", "default": false, "description": "Switch to the task's tab immediately."}
                }
            },
            {
                "type": "object",
                "description": "Start a tracked coding-agent task; the prompt is typed into the agent after its startup delay. Optionally isolated in a git worktree + branch.",
                "required": ["kind", "title", "prompt"],
                "properties": {
                    "kind": {"const": "agent_task"},
                    "title": {"type": "string"},
                    "prompt": {"type": "string"},
                    "agent": {"type": "string", "description": "Agent preset name. Defaults to the configured default agent."},
                    "cwd": {"type": "string"},
                    "worktree": {"type": "boolean", "default": false},
                    "base": {"type": "string", "description": "Base ref for the worktree (defaults to HEAD)."},
                    "activate": {"type": "boolean", "default": true}
                }
            },
            {
                "type": "object",
                "description": "Show a toast in the status bar.",
                "required": ["kind", "message"],
                "properties": {
                    "kind": {"const": "notify"},
                    "message": {"type": "string"},
                    "level": tone_schema()
                }
            },
            {
                "type": "object",
                "description": "Switch to another tab.",
                "required": ["kind", "tab"],
                "properties": {
                    "kind": {"const": "select_tab"},
                    "tab": {"type": "string"}
                }
            },
            {
                "type": "object",
                "description": "Approve or reject a pending ACP permission request.",
                "required": ["kind", "request_id", "decision"],
                "properties": {
                    "kind": {"const": "permission_respond"},
                    "request_id": {"type": "string"},
                    "decision": {"type": "string", "enum": ["allow_once", "allow_always", "reject"]}
                }
            },
            {
                "type": "object",
                "description": "Open an agent-defined custom dialog registered with ui_register_dialog.",
                "required": ["kind", "dialog_id"],
                "properties": {
                    "kind": {"const": "open_dialog"},
                    "dialog_id": {"type": "string"}
                }
            }
        ]
    })
}

/// JSON schema for a widget placed in a sidebar panel.
fn widget_schema() -> Value {
    json!({
        "type": "object",
        "description": "Declarative sidebar widget. Common optional fields: id, title, subtitle. `kind` selects the body; the remaining fields depend on the kind.",
        "properties": {
            "id": {"type": "string", "description": "Optional stable widget id. Auto-generated when omitted."},
            "title": {"type": "string", "description": "Widget heading (max 120 chars)."},
            "subtitle": {"type": "string", "description": "Small italic line under the title."},
            "kind": {
                "type": "string",
                "enum": ["text", "list", "table", "key_value", "progress", "actions", "tasks", "activity", "workspace_info", "divider"],
                "description": "Body kind."
            },
            "text": {"type": "string", "description": "[text] Markdown-lite body: '# ' / '## ' headings, '- ' bullets, **bold**, `code`."},
            "items": {
                "type": "array",
                "description": "[list] Items to show.",
                "items": {
                    "type": "object",
                    "required": ["label"],
                    "properties": {
                        "label": {"type": "string"},
                        "detail": {"type": "string"},
                        "badge": {"type": "string"},
                        "tone": tone_schema()
                    }
                }
            },
            "columns": {"type": "array", "items": {"type": "string"}, "description": "[table] Column headings (1-8)."},
            "rows": {"type": "array", "items": {"type": "array", "items": {"type": "string"}}, "description": "[table] Rows; each row must have one cell per column."},
            "pairs": {
                "type": "array",
                "description": "[key_value] Key/value pairs.",
                "items": {
                    "type": "object",
                    "required": ["key", "value"],
                    "properties": {"key": {"type": "string"}, "value": {"type": "string"}}
                }
            },
            "value": {"type": "number", "description": "[progress] Percentage between 0 and 100."},
            "label": {"type": "string", "description": "[progress] Optional bar label."},
            "detail": {"type": "string", "description": "[progress] Optional line under the bar."},
            "tone": tone_schema(),
            "buttons": {"type": "array", "items": button_schema(), "description": "[actions] Clickable buttons (max 16)."},
            "limit": {"type": "integer", "description": "[activity] Number of recent events to show (1-100, default 8)."}
        },
        "required": ["kind"]
    })
}

fn body_schema() -> Value {
    json!({
        "type": "object",
        "description": "New widget body: same shape as a widget without id/title/subtitle. Must have the same `kind` as the existing widget.",
        "properties": {
            "kind": {"type": "string", "enum": ["text", "list", "table", "key_value", "progress", "actions", "tasks", "activity", "workspace_info", "divider"]},
            "text": {"type": "string"},
            "items": {"type": "array", "items": {"type": "object"}},
            "columns": {"type": "array", "items": {"type": "string"}},
            "rows": {"type": "array", "items": {"type": "array", "items": {"type": "string"}}},
            "pairs": {"type": "array", "items": {"type": "object"}},
            "value": {"type": "number"},
            "label": {"type": "string"},
            "detail": {"type": "string"},
            "tone": tone_schema(),
            "buttons": {"type": "array", "items": button_schema()},
            "limit": {"type": "integer"}
        },
        "required": ["kind"]
    })
}

fn side_schema() -> Value {
    json!({"type": "string", "enum": ["left", "right"], "description": "Sidebar panel to target."})
}

fn task_spec_schema() -> Value {
    json!({
        "type": "object",
        "description": "A structured task contract. Provide `prompt` (agent task) or `command` (shell command), not both. Without either, the default agent opens interactively.",
        "properties": {
            "title": {"type": "string", "description": "Short task title shown in the sidebar."},
            "prompt": {"type": "string", "description": "Job brief sent to the agent (via ACP session/prompt or PTY)."},
            "agent": {"type": "string", "description": "Agent preset name (shell, opencode, claude, codex, antigravity, ...). Defaults to the configured default agent for prompt tasks."},
            "command": {"type": "string", "description": "Shell command line to run instead of an agent."},
            "cwd": {"type": "string", "description": "Working directory (defaults to active tab workspace)."},
            "worktree": {"type": "boolean", "default": false, "description": "Create an isolated git worktree + branch konsol/<slug> for this task."},
            "base": {"type": "string", "description": "Base ref for the worktree (defaults to HEAD)."},
            "activate": {"type": "boolean", "description": "Switch to the task's tab immediately."},
            "parent": {"type": "string", "description": "Optional parent task id (or 'orchestrator') for delegated child tasks. Auto-filled from per-task MCP URL when omitted."},
            "role": {"type": "string", "enum": ["explorer", "implementer", "reviewer", "integrator"], "description": "Task role profile; sets default permission policy and context guidance."},
            "scope": {
                "type": "object",
                "description": "Optional file/path contract for parallel work.",
                "properties": {
                    "writable": {"type": "array", "items": {"type": "string"}, "description": "Paths/prefixes this task may modify."},
                    "readonly": {"type": "array", "items": {"type": "string"}, "description": "Reference paths that must not be modified."}
                }
            },
            "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Task ids/titles that must reach `done` before this task starts (DAG scheduling)."},
            "verify_cmd": {"type": "string", "description": "Shell verification command run automatically before marking the task `done` (e.g. 'cargo test')."},
            "max_verify_retries": {"type": "integer", "default": 2, "description": "How many times to feed failing verification output back to the agent before failing."},
            "permission_policy": {"type": "string", "enum": ["auto_in_worktree", "auto_all", "ask_user", "read_only"], "description": "How ACP permission requests are handled."},
            "runtime": {"type": "string", "enum": ["auto", "pty", "acp"], "description": "Driver backend: 'auto' (ACP when available, else PTY), 'acp', or 'pty'."}
        },
        "required": ["title"]
    })
}

/// All tools exposed by Konsol, in a stable presentation order.
pub fn all_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "konsol_get_state",
            title: "Get workspace state",
            description: "Return a full JSON snapshot of the Konsol workspace: tabs, terminals, sidebar panels and widgets (including action ids), tasks, worktrees, activity feed, available agent presets and the MCP endpoint. Call this first to discover ids before acting.",
            input_schema: obj(json!({}), &[]),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "ui_add_widget",
            title: "Add sidebar widget",
            description: "Add a declarative widget to the LEFT or RIGHT sidebar of a tab. Widget kinds: text, list, table, key_value, progress, actions, tasks, activity, workspace_info, divider. Use `actions` widgets to give the user run buttons whose behaviour you define (terminal_input, open_tab, run_command, agent_task, notify, select_tab). Widgets and buttons may carry explicit ids; missing ids are generated and returned. The panel is rendered immediately.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "side": side_schema(),
                    "widget": widget_schema()
                }),
                &["side", "widget"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "ui_update_widget",
            title: "Update sidebar widget",
            description: "Update a widget's title, subtitle and/or body in place. The replacement body must keep the same `kind`. Setting title or subtitle to an empty string clears it. Returns the updated widget.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "side": side_schema(),
                    "widget_id": {"type": "string", "description": "Id of the widget to update."},
                    "title": {"type": "string", "description": "New title ('' clears)."},
                    "subtitle": {"type": "string", "description": "New subtitle ('' clears)."},
                    "body": body_schema()
                }),
                &["side", "widget_id"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "ui_remove_widget",
            title: "Remove sidebar widget",
            description: "Remove a widget (and its buttons) from a sidebar panel.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "side": side_schema(),
                    "widget_id": {"type": "string"}
                }),
                &["side", "widget_id"],
            ),
            read_only: false,
            destructive: true,
        },
        ToolDef {
            name: "ui_clear_panel",
            title: "Clear sidebar panel",
            description: "Remove widgets from a sidebar panel. With keep_system=true (default) the live system widgets (tasks, activity, workspace_info) survive and only custom widgets are removed.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "side": side_schema(),
                    "keep_system": {"type": "boolean", "default": true}
                }),
                &["side"],
            ),
            read_only: false,
            destructive: true,
        },
        ToolDef {
            name: "ui_set_panel_title",
            title: "Set panel title",
            description: "Change the title shown in the border of a sidebar panel.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "side": side_schema(),
                    "title": {"type": "string"}
                }),
                &["side", "title"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "ui_register_dialog",
            title: "Register custom dialog",
            description: "Register or replace an agent-defined modal dialog. The dialog has a title, optional wrapped body text, optional text input fields and buttons whose actions run with the originating tab. Use `{{field_id}}` in actions to substitute input values. Open it via ui_open_dialog or an ActionSpec open_dialog button. Read-only tasks cannot manage dialogs; dialogs are owned by the creating task, cannot use permission_respond, and critical run_command actions require explicit confirmation.",
            input_schema: obj(
                json!({
                    "id": {"type": "string", "description": "Dialog id (letters, digits, _ -). Auto-generated when omitted."},
                    "title": {"type": "string", "description": "Dialog title (max 120 chars)."},
                    "body": {"type": "string", "description": "Optional body text (max 4000 chars)."},
                    "fields": {
                        "type": "array",
                        "description": "Optional text input fields (max 8).",
                        "items": {
                            "type": "object",
                            "required": ["id", "label"],
                            "properties": {
                                "id": {"type": "string", "description": "Field id used in {{id}} placeholders."},
                                "label": {"type": "string"},
                                "default": {"type": "string", "default": ""},
                                "placeholder": {"type": "string"}
                            }
                        }
                    },
                    "buttons": {
                        "type": "array",
                        "description": "Buttons (1-8).",
                        "items": {
                            "type": "object",
                            "required": ["label", "action"],
                            "properties": {
                                "label": {"type": "string"},
                                "tone": tone_schema(),
                                "close": {"type": "boolean", "default": true, "description": "Close the dialog before running the action."},
                                "action": action_schema()
                            }
                        }
                    }
                }),
                &["title", "buttons"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "ui_remove_dialog",
            title: "Remove custom dialog",
            description: "Remove a registered custom dialog by id.",
            input_schema: obj(
                json!({
                    "dialog_id": {"type": "string"}
                }),
                &["dialog_id"],
            ),
            read_only: false,
            destructive: true,
        },
        ToolDef {
            name: "ui_open_dialog",
            title: "Open custom dialog",
            description: "Open a registered custom dialog as a modal overlay.",
            input_schema: obj(
                json!({
                    "dialog_id": {"type": "string"}
                }),
                &["dialog_id"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "action_invoke",
            title: "Press a sidebar action",
            description: "Execute a button action by its action id (explicit button id or auto-assigned id returned by ui_add_widget / konsol_get_state). The action runs with the tab that owns the button as its context, exactly as if the user clicked it.",
            input_schema: obj(
                json!({
                    "action_id": {"type": "string", "description": "Button/action id."}
                }),
                &["action_id"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "notify",
            title: "Show toast",
            description: "Show a short toast notification in the status bar and record it in the activity feed.",
            input_schema: obj(
                json!({
                    "message": {"type": "string"},
                    "level": tone_schema()
                }),
                &["message"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "tab_create",
            title: "Open tab",
            description: "Open a new tab with its own terminal and default sidebars. Provide `agent` (preset name) or `command` (shell command line to run via the shell); neither opens the default shell. `agent` and `command` are mutually exclusive.",
            input_schema: obj(
                json!({
                    "title": {"type": "string", "description": "Tab title (defaults to the program/agent name)."},
                    "agent": {"type": "string", "description": "Agent preset name: shell, opencode, claude, codex, antigravity, ..."},
                    "command": {"type": "string", "description": "Shell command line to run."},
                    "cwd": {"type": "string", "description": "Working directory (defaults to the active tab's workspace)."},
                    "activate": {"type": "boolean", "default": true, "description": "Switch to the new tab."}
                }),
                &[],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "tab_select",
            title: "Select tab",
            description: "Switch the active tab (id, exact title, or 1-based index).",
            input_schema: obj(json!({"tab": tab_ref()}), &["tab"]),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "tab_rename",
            title: "Rename tab",
            description: "Rename a tab.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "title": {"type": "string"}
                }),
                &["tab", "title"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "tab_close",
            title: "Close tab",
            description: "Close a tab and terminate its terminal process. Tasks attached to the tab are marked cancelled.",
            input_schema: obj(json!({"tab": tab_ref()}), &["tab"]),
            read_only: false,
            destructive: true,
        },
        ToolDef {
            name: "tab_list",
            title: "List tabs",
            description: "List open tabs with their ids, titles, workspaces, programs and live status.",
            input_schema: obj(json!({}), &[]),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "terminal_send",
            title: "Type into terminal",
            description: "Type text into a tab's terminal. Multi-line text is wrapped in bracketed-paste sequences when the running program enabled that mode; otherwise newlines become spaces. Set submit=false to type without pressing Enter. Scrollback resets to the live viewport.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "text": {"type": "string", "description": "Text to type."},
                    "submit": {"type": "boolean", "default": true, "description": "Press Enter after typing."}
                }),
                &["text"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "terminal_key",
            title: "Send key to terminal",
            description: "Send a named key or key combination: enter, esc, tab, backtab, backspace, delete, insert, space, up, down, left, right, home, end, pageup, pagedown, f1..f12, ctrl-a..ctrl-z (e.g. ctrl-c), or a single character.",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "key": {"type": "string", "description": "Key name such as 'enter', 'ctrl-c', 'up', 'f5'."}
                }),
                &["key"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "terminal_read",
            title: "Read terminal screen",
            description: "Return the current terminal screen as plain text (rendered by the embedded VT100 emulator), plus liveness, exit code, bytes read and idle time. Set include_scrollback=true to include history; max_lines limits the tail (default 400).",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "include_scrollback": {"type": "boolean", "default": false},
                    "max_lines": {"type": "integer", "default": 400, "description": "Keep at most this many trailing lines (1-5000)."}
                }),
                &[],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "terminal_wait",
            title: "Wait for terminal",
            description: "Wait until a condition holds on a terminal, then return the screen text. Modes (`until`): 'text' (screen contains `text`), 'regex' (screen matches `pattern`), 'idle' (no output for `idle_ms`), 'exit' (process ended). With fresh=true the condition only counts new output produced after this call. Returns {matched, reason, elapsed_ms, screen}; a timeout returns matched=false (not an error).",
            input_schema: obj(
                json!({
                    "tab": tab_ref(),
                    "until": {"type": "string", "enum": ["text", "regex", "idle", "exit"], "description": "Condition to wait for."},
                    "text": {"type": "string", "description": "[until=text] Substring to look for."},
                    "pattern": {"type": "string", "description": "[until=regex] Regular expression to match against the screen text."},
                    "idle_ms": {"type": "integer", "default": 1500, "description": "[until=idle] Silence duration in milliseconds."},
                    "timeout_ms": {"type": "integer", "default": 30000, "description": "Maximum wait (100-600000 ms)."},
                    "fresh": {"type": "boolean", "default": false, "description": "Only match output produced after this call."}
                }),
                &["until"],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "terminal_interrupt",
            title: "Interrupt terminal",
            description: "Send Ctrl+C to a tab's terminal (does not close the tab).",
            input_schema: obj(json!({"tab": tab_ref()}), &[]),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_create",
            title: "Create and start task",
            description: "Create a tracked task and start it in a new tab. Prompt tasks spawn an agent preset and type `prompt` after its startup delay; unless [inject_agent_context] is disabled, a short Konsol footer (task id, MCP endpoint, task_set_status / message_send instructions) is appended so the worker can report back. Command tasks run a shell command. Set worktree=true to create an isolated git worktree (branch konsol/<slug>) and run there. Tasks appear in the sidebar Tasks widget with status starting -> working -> waiting (idle) -> done/failed. activate defaults to false so the user's current view is not disturbed.",
            input_schema: task_spec_schema(),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_orchestrate",
            title: "Start tasks in parallel",
            description: "Create and start several tasks at once (e.g. one coding agent per worktree). Each entry has the same shape as task_create. Returns the created tasks and any per-task errors without stopping on the first failure.",
            input_schema: obj(
                json!({
                    "tasks": {"type": "array", "items": task_spec_schema(), "description": "Tasks to start."},
                    "activate": {"type": "boolean", "default": false, "description": "Switch to each task's tab as it is created."}
                }),
                &["tasks"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "delegate_task",
            title: "Delegate task to a child agent",
            description: "Start a child agent task under a parent (lineage) with an optional role, scope, DAG dependencies, verification command, permission policy and runtime (ACP or PTY). When connected via Konsol's per-task MCP URL, `parent` defaults to your own task id automatically. With wait=true the call blocks until the child finishes (done/failed/cancelled) and returns its structured result.",
            input_schema: obj(
                json!({
                    "parent": {"type": "string", "description": "Parent task id (auto-filled from your per-task MCP URL when omitted, or 'orchestrator')."},
                    "title": {"type": "string", "description": "Short title for the child thread."},
                    "prompt": {"type": "string", "description": "The job brief sent to the child agent."},
                    "agent": {"type": "string", "description": "Agent preset for the child (claude, codex, opencode, antigravity, ...). Defaults to the configured default agent."},
                    "cwd": {"type": "string", "description": "Working directory (defaults to the parent's active workspace)."},
                    "worktree": {"type": "boolean", "default": false, "description": "Run the child in an isolated git worktree + branch konsol/<slug>."},
                    "base": {"type": "string", "description": "Base ref for the worktree (defaults to HEAD)."},
                    "role": {"type": "string", "enum": ["explorer", "implementer", "reviewer", "integrator"], "description": "Role profile for the child task."},
                    "scope": {
                        "type": "object",
                        "properties": {
                            "writable": {"type": "array", "items": {"type": "string"}},
                            "readonly": {"type": "array", "items": {"type": "string"}}
                        }
                    },
                    "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Task ids that must complete before this child starts."},
                    "verify_cmd": {"type": "string", "description": "Verification command run automatically before marking the child done."},
                    "max_verify_retries": {"type": "integer", "default": 2},
                    "permission_policy": {"type": "string", "enum": ["auto_in_worktree", "auto_all", "ask_user", "read_only"]},
                    "runtime": {"type": "string", "enum": ["auto", "pty", "acp"]},
                    "wait": {"type": "boolean", "default": false, "description": "Block until the child reaches a terminal status and return its result."},
                    "timeout_ms": {"type": "integer", "default": 300000, "description": "Maximum wait when wait=true (1000-3600000 ms)."}
                }),
                &["title", "prompt"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "orchestration_start_agent",
            title: "Start stopped roster agent(s) (Lead/Manager)",
            description: "Start or restart stopped roster agents in your orchestration room. Only the room's Lead / Manager agent (or an unscoped user/orchestrator call) may use this; running agents are left untouched. Stop/cancelled/failed/done agents are relaunched with their configured role, model, effort and runtime. With `agent` omitted, every stopped specialist in the room except the caller is started. `agent` accepts a roster agent id (e.g. oa-9), its task id, an agent preset name (claude, opencode, ...), or a role title (Research, Implementation, ...). Returns started agents with their task_id/tab_id/status plus which agents were already running.",
            input_schema: obj(
                json!({
                    "orch_id": {"type": "string", "description": "Orchestration room id (defaults to the caller's room, or the active room when unscoped)."},
                    "agent": {"type": "string", "description": "Optional target roster agent: agent id (oa-9), task id, preset name (claude/opencode/...) or role title (Research). Omit (or '*') to start all stopped specialists except the caller."}
                }),
                &[],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_wait",
            title: "Wait for task",
            description: "Block until a task reaches a terminal status (done, failed or cancelled) or the timeout expires. Returns {timed_out, elapsed_ms, status, task, screen_tail}. Use it to collect the result of a child started with delegate_task { wait: false } or to wait for any running task to finish.",
            input_schema: obj(
                json!({
                    "task": task_ref(),
                    "timeout_ms": {"type": "integer", "default": 300000, "description": "Maximum wait (1000-3600000 ms)."}
                }),
                &["task"],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "task_list",
            title: "List tasks",
            description: "List all tracked tasks with status, agent, tab id and worktree.",
            input_schema: obj(json!({}), &[]),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "task_get",
            title: "Get task",
            description: "Get a single task's record and, when its terminal still exists, a short screen snapshot.",
            input_schema: obj(json!({"task": task_ref()}), &["task"]),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "task_send",
            title: "Send follow-up to task (steer or queue)",
            description: "Send a follow-up prompt to a task. `mode`: 'auto' (default) types immediately when the terminal is idle and queues while the agent is busy; 'steer' types immediately into the running session; 'queue' always waits in the task's persisted queue until the terminal has been silent for queue_idle_ms. Queued prompts are delivered in order and are visible in the task's `queue` field. Marks the task working again.",
            input_schema: obj(
                json!({
                    "task": task_ref(),
                    "text": {"type": "string"},
                    "submit": {"type": "boolean", "default": true},
                    "mode": {"type": "string", "enum": ["auto", "steer", "queue"], "default": "auto", "description": "Delivery mode: auto, steer (immediate) or queue."}
                }),
                &["task", "text"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_interrupt",
            title: "Interrupt task",
            description: "Send Ctrl+C to the task's terminal without changing its status.",
            input_schema: obj(json!({"task": task_ref()}), &["task"]),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_cancel",
            title: "Cancel task",
            description: "Cancel a task: mark it cancelled, clear its queue, send Ctrl+C, and optionally close its tab (killing the process). With cascade=true (default) every descendant task delegated under it is cancelled too, exactly like stopping a parent stops the agents it delegated to.",
            input_schema: obj(
                json!({
                    "task": task_ref(),
                    "close_tab": {"type": "boolean", "default": false},
                    "cascade": {"type": "boolean", "default": true, "description": "Also cancel all child/descendant tasks."}
                }),
                &["task"],
            ),
            read_only: false,
            destructive: true,
        },
        ToolDef {
            name: "task_set_status",
            title: "Report task status",
            description: "Let an agent (or orchestrator) report a task's status explicitly: queued, starting, working, waiting, done, failed or cancelled, with an optional short note. `task` defaults to your own task id when connected via Konsol's per-task MCP URL.",
            input_schema: obj(
                json!({
                    "task": task_ref(),
                    "status": {"type": "string", "enum": ["queued", "starting", "working", "waiting", "done", "failed", "cancelled"]},
                    "note": {"type": "string", "description": "Optional short note shown under the task title."}
                }),
                &["status"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_complete",
            title: "Submit structured task completion",
            description: "Submit a structured completion handoff for a worker task (summary, files changed, verification notes, risks, followups). If the task has a `verify_cmd`, Konsol runs the verification gate before finalising `done` and feeds failures back to the agent automatically. `task` defaults to your own task id when connected via Konsol's per-task MCP URL.",
            input_schema: obj(
                json!({
                    "task": task_ref(),
                    "summary": {"type": "string", "description": "Concise summary of what was accomplished."},
                    "files_changed": {"type": "array", "items": {"type": "string"}, "description": "List of modified or created files."},
                    "verification": {"type": "string", "description": "What tests/checks were run and their outcome."},
                    "risks": {"type": "array", "items": {"type": "string"}, "description": "Known edge cases, assumptions or risks."},
                    "followups": {"type": "array", "items": {"type": "string"}, "description": "Recommended next steps or follow-up tasks."}
                }),
                &["summary"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "task_verify",
            title: "Run task verification gate",
            description: "Start a task's configured `verify_cmd` (or an operator-supplied `command`) asynchronously in the task's workspace/worktree. Returns `{ verifying: true, task_id, command, epoch }`; poll `task_get`/`task_wait` for `task.verification`.",
            input_schema: obj(
                json!({
                    "task": task_ref(),
                    "command": {"type": "string", "description": "Optional override shell command instead of the task's configured verify_cmd."}
                }),
                &[],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "permission_list",
            title: "List ACP permission requests",
            description: "List ACP permission requests recorded by Konsol. Set pending_only=true to see only approvals awaiting a decision.",
            input_schema: obj(
                json!({
                    "pending_only": {"type": "boolean", "default": false}
                }),
                &[],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "permission_respond",
            title: "Respond to ACP permission request",
            description: "Approve (`allow_once` or `allow_always`) or `reject` a pending ACP permission request by its `request_id`.",
            input_schema: obj(
                json!({
                    "request_id": {"type": "string", "description": "Permission request id (e.g. 'perm-1')."},
                    "decision": {"type": "string", "enum": ["allow_once", "allow_always", "reject"]}
                }),
                &["request_id", "decision"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "message_send",
            title: "Send agent message",
            description: "Send a structured message to another agent's inbox, or to `to: \"*\"` to broadcast to every task. This is the non-intrusive way for agents to talk to each other (workers report to `orchestrator`, the lead answers with follow-ups). Set deliver=true to ALSO type the message into the recipient's task terminal when it exists. Messages are stored in the workspace snapshot (`messages`) and shown in the activity feed.",
            input_schema: obj(
                json!({
                    "from": {"type": "string", "description": "Sender identity, usually your task id (e.g. 'task-3') or 'orchestrator'."},
                    "to": {"type": "string", "description": "Recipient task id/title, 'orchestrator', or '*' for a broadcast."},
                    "message": {"type": "string", "description": "Message body."},
                    "deliver": {"type": "boolean", "default": false, "description": "Also type the message into the recipient's terminal (if the recipient is an open task)."}
                }),
                &["to", "message"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "message_inbox",
            title: "Read agent inbox",
            description: "Read messages addressed to a task (or to everyone via broadcast). `task` defaults to your own task id when connected via Konsol's per-task MCP URL. Set mark_read=true to mark returned messages as read.",
            input_schema: obj(
                json!({
                    "task": {"type": "string", "description": "Whose inbox to read: a task id/title or 'orchestrator' (defaults to caller task id)."},
                    "unread_only": {"type": "boolean", "default": false, "description": "Return only unread messages."},
                    "mark_read": {"type": "boolean", "default": false, "description": "Mark returned messages as read."}
                }),
                &[],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "worktree_create",
            title: "Create git worktree",
            description: "Create an isolated git worktree for the repository containing `repo` (default: active tab workspace). A new branch 'konsol/<slug>' is created from `base` (default HEAD) and checked out in the configured worktree root. Returns the path, branch, base and record id. Use the path as cwd for tabs or tasks.",
            input_schema: obj(
                json!({
                    "name": {"type": "string", "description": "Worktree/branch short name; slugified for the branch and directory."},
                    "repo": {"type": "string", "description": "Path inside the git repository (defaults to active tab workspace)."},
                    "base": {"type": "string", "description": "Base ref (branch, tag or commit; defaults to HEAD)."}
                }),
                &["name"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "worktree_list",
            title: "List worktrees",
            description: "List worktrees created by Konsol, optionally filtered to one repository.",
            input_schema: obj(
                json!({
                    "repo": {"type": "string", "description": "Optional repository path filter."}
                }),
                &[],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "worktree_remove",
            title: "Remove git worktree",
            description: "Remove a Konsol-managed git worktree and optionally delete its branch. A branch with commits that are on no other branch is kept. Fails on dirty worktrees unless force=true.",
            input_schema: obj(
                json!({
                    "path": {"type": "string", "description": "Worktree path as returned by worktree_create/worktree_list."},
                    "force": {"type": "boolean", "default": false},
                    "delete_branch": {"type": "boolean", "default": true}
                }),
                &["path"],
            ),
            read_only: false,
            destructive: true,
        },
        ToolDef {
            name: "worktree_merge",
            title: "Merge git worktree branch",
            description: "Merge a Konsol-managed worktree branch back into the repository's current branch (or `target_branch`). Supports regular merge or `squash: true`, and optional cleanup (`remove_after: true`). The merge is built in a temporary worktree and, when the task has a `verify_cmd`, verified before the target branch advances; on conflict or failed verification the target branch and the user's checkout stay unchanged.",
            input_schema: obj(
                json!({
                    "task": {"type": "string", "description": "Task id/title whose worktree branch should be merged."},
                    "path": {"type": "string", "description": "Worktree path (alternative to `task`)."},
                    "target_branch": {"type": "string", "description": "Branch to merge into (defaults to current repo branch)."},
                    "squash": {"type": "boolean", "default": false, "description": "Perform a squash merge and commit."},
                    "message": {"type": "string", "description": "Optional commit message for the merge/squash commit."},
                    "remove_after": {"type": "boolean", "default": false, "description": "Remove the worktree and delete its branch after a clean merge."}
                }),
                &[],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "git_diff",
            title: "Inspect git changes",
            description: "Return git status, diff --stat and unified diff for a directory: a task's worktree, an explicit `path`, or the active tab's workspace. The diff is truncated to max_chars (default 40000).",
            input_schema: obj(
                json!({
                    "path": {"type": "string", "description": "Directory to inspect (defaults to active tab workspace)."},
                    "task": {"type": "string", "description": "Inspect this task's worktree/cwd instead of path."},
                    "max_chars": {"type": "integer", "default": 40000, "description": "Maximum diff characters (1000-500000)."}
                }),
                &[],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "toolbar_get",
            title: "Inspect customizable Action Ribbon (toolbar)",
            description: "Inspect the customizable UI Action Ribbon located between the top tab bar and the terminal/workspace area. Returns global buttons, per-project buttons, active directory/project info, and current layout mode (`empty`, `single_line`, or `multi_line_tui`). Call this first to see existing buttons before customizing.",
            input_schema: obj(
                json!({
                    "scope": {"type": "string", "enum": ["all", "global", "project"], "description": "Which button scope to inspect (default: all)."},
                    "cwd": {"type": "string", "description": "Optional project directory path to inspect (defaults to active project/tab directory)."}
                }),
                &[],
            ),
            read_only: true,
            destructive: false,
        },
        ToolDef {
            name: "toolbar_upsert_button",
            title: "Add or update Action Ribbon button",
            description: "Add or update a clickable button in Konsol's customizable Action Ribbon (either `global` for every workspace or `project` for a specific project directory). Supports single-line glyphs (`icon: \"▶\"`) or 2-line ASCII/Unicode TUI art icons (`icon: [\"╭─▶─╮\", \"╰───╯\"]`) rendered as compact 3-line mini-TUI tiles. Clicking the button executes `action` (e.g. `run_command`, `terminal_input`, `open_tab`, `agent_task`).",
            input_schema: obj(
                json!({
                    "scope": {"type": "string", "enum": ["global", "project"], "default": "project", "description": "Target `global` (universal across all directories) or `project` (scoped to `cwd` / active project)."},
                    "cwd": {"type": "string", "description": "Project directory path when scope is `project` (defaults to active project/tab directory)."},
                    "button": {
                        "type": "object",
                        "required": ["label", "action"],
                        "properties": {
                            "id": {"type": "string", "description": "Stable button id (auto-generated if omitted; reuse to update in place)."},
                            "label": {"type": "string", "description": "Short button label (max 32 chars)."},
                            "icon": {
                                "description": "Optional icon: a predefined name (see `get_help`: run, test, build, branch, deploy, docker, ...), a single-line glyph or emoji (e.g. \"▶\", \"🚀\"), or array of 1-2 ASCII/Unicode TUI art lines (max 20 chars each) shown above the label.",
                                "oneOf": [
                                    {"type": "string"},
                                    {"type": "array", "items": {"type": "string"}, "maxItems": 2}
                                ]
                            },
                            "icon_only": {"type": "boolean", "default": false, "description": "Render only the plain icon glyph/art (hide the text label); label is still required as metadata."},
                            "description": {"type": "string", "description": "Optional short description shown in the Project overview toolbar editor."},
                            "tone": {"type": "string", "enum": ["neutral", "accent", "success", "warning", "danger", "info", "muted"]},
                            "action": action_schema()
                        }
                    }
                }),
                &["button"],
            ),
            read_only: false,
            destructive: false,
        },
        ToolDef {
            name: "toolbar_remove_button",
            title: "Remove Action Ribbon button",
            description: "Remove a button by `id` from the customizable Action Ribbon (`global` or `project` scope).",
            input_schema: obj(
                json!({
                    "id": {"type": "string", "description": "Button id to remove."},
                    "scope": {"type": "string", "enum": ["global", "project"], "default": "project"},
                    "cwd": {"type": "string", "description": "Project directory path when scope is `project`."}
                }),
                &["id"],
            ),
            read_only: false,
            destructive: false,
        },
    ]
}

pub fn all_tools_json() -> Value {
    Value::Array(all_tools().iter().map(ToolDef::to_json).collect())
}

/// Result payload for `tools/list`.
pub fn tools_list() -> Value {
    json!({ "tools": all_tools().iter().map(ToolDef::to_json).collect::<Vec<_>>() })
}

pub fn resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": "konsol://state",
                "name": "Workspace state",
                "description": "Live JSON snapshot of tabs, sidebars, tasks, worktrees and activity (same as konsol_get_state).",
                "mimeType": "application/json"
            },
            {
                "uri": "konsol://help",
                "name": "Konsol MCP guide",
                "description": "How to build sidebar UIs, actions, task orchestration and terminal automation with Konsol's MCP tools, with JSON examples.",
                "mimeType": "text/markdown"
            }
        ]
    })
}

pub fn prompts_list() -> Value {
    json!({"prompts": []})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn tool_names_are_unique_and_schemas_are_objects() {
        let tools = all_tools();
        let mut names = HashSet::new();
        for tool in &tools {
            assert!(names.insert(tool.name), "duplicate tool {}", tool.name);
            assert_eq!(tool.input_schema["type"], json!("object"));
            assert!(!tool.description.is_empty());
        }
        assert!(tools.len() >= 42);
        for expected in [
            "delegate_task",
            "orchestration_start_agent",
            "task_wait",
            "task_complete",
            "task_verify",
            "permission_list",
            "permission_respond",
            "worktree_merge",
            "message_send",
            "message_inbox",
            "action_invoke",
            "toolbar_get",
            "toolbar_upsert_button",
            "toolbar_remove_button",
            "ui_register_dialog",
            "ui_remove_dialog",
            "ui_open_dialog",
        ] {
            assert!(names.contains(expected), "missing tool {expected}");
        }
    }

    #[test]
    fn every_tool_serializes_with_schema() {
        let list = all_tools_json();
        let arr = list.as_array().unwrap();
        for t in arr {
            assert!(t.get("inputSchema").is_some());
            assert!(t.get("annotations").is_some());
        }
    }
}
