//! Content served for `resources/read` of `konsol://help`.

pub const HELP_MD: &str = r#"# Konsol MCP guide

Konsol is an MCP-customisable terminal workspace. Every tab has a real PTY in
the centre and two declarative sidebars (left / right) that **you** shape over
MCP. You can also drive terminals, create tabs, inspect screens, and orchestrate
parallel coding-agent tasks in isolated git worktrees.

## Mental model

- **Tab**: one terminal + a left panel + a right panel. `tab-1`, `tab-2`, ...
- **Panel**: title + ordered list of widgets. Each sidebar is one panel.
- **Widget**: declarative UI block (`kind` selects the body).
- **Button / action**: a widget button carries an `action` executed when the
  user clicks it (or when you call `action_invoke`).
- **Task**: a tracked agent or shell job started by Konsol, shown in `tasks`
  widgets. Each task owns a tab.
- **Worktree**: an isolated git worktree + branch `konsol/<slug>` for a task.

Always call `konsol_get_state` first to learn tab ids, widget ids and action ids.

## Left panel layout

The left panel always starts with a fixed navigation section rendered by Konsol:

- **General**: the terminals the user opened themselves (plus `+ New shell`).
  Those opened for a project, for example by an Action Ribbon button, are in the
  **Shells** list under that project. Below it, **Files** lists the files of the
  project; the user can edit them in Konsol, so a file you change may be open
  there. Text that is not saved is kept, and the user is asked.
- **Orchestration**: the task tree (delegated children are indented under their
  parent) plus **`+ New`**, a dialog that asks for a name, an agent preset and an
  optional prompt + git-worktree toggle.

Custom widgets you add to the `left` side appear below this navigation for the
active tab; `ui_clear_panel { side: "left" }` only touches those custom widgets.

## Sidebar widgets

Use `ui_add_widget` with `{ tab?, side: "left"|"right", widget: {...} }`.
`ui_update_widget` replaces title/subtitle/body in place (same `kind`),
`ui_remove_widget` removes one, `ui_clear_panel { keep_system: true }` removes
custom widgets while keeping system ones, and `ui_set_panel_title` renames the
panel border.

| kind | fields | use |
|------|--------|-----|
| `text` | `text` (markdown-lite: `#`/`##`, `-` bullets, `**bold**`, `` `code` ``) | instructions, summaries |
| `list` | `items: [{label, detail?, badge?, tone?}]` | steps, findings |
| `table` | `columns: [..], rows: [[..]]` | comparisons, file lists |
| `key_value` | `pairs: [{key, value}]` | facts, env info |
| `progress` | `value` (0-100), `label?`, `detail?`, `tone?` | build / task progress |
| `actions` | `buttons: [{label, id?, description?, tone?, action}]` | run buttons |
| `tasks` | — | live task list (system) |
| `activity` | `limit?` | recent events (system) |
| `workspace_info` | — | workspace/MCP summary (system) |
| `divider` | — | horizontal rule |

Tones: `neutral`, `accent`, `success`, `warning`, `danger`, `info`, `muted`.

### Buttons and actions

A button's `id` is its action id. Omit it and Konsol assigns one (`act-1`, ...)
which is returned by `ui_add_widget` and visible in `konsol_get_state`.
`action_invoke { action_id }` runs the same action as clicking.

Action kinds (`action.kind`):

1. `terminal_input` — `{ text, submit? = true }`: type into the owning tab's
   terminal (multi-line text uses bracketed paste when supported).
2. `open_tab` — `{ title?, agent?, command?, cwd? }`: open a tab with an agent
   preset (`claude`, `opencode`, `codex`, `antigravity`, ...) or shell command.
3. `run_command` — `{ title, command, cwd?, worktree? = false, activate? = false }`:
   start a tracked shell-command task in a new tab. As an Action Ribbon button
   without a worktree it opens a shell of the project that runs the command and
   stays usable afterwards. The button uses the same shell again and restarts a
   command that is still running.
4. `agent_task` — `{ title, prompt, agent?, cwd?, worktree? = false, base?, activate? = true }`:
   start a tracked coding-agent task; the prompt is typed after the agent's
   startup delay.
5. `notify` — `{ message, level? }`: toast in the status bar.
6. `select_tab` — `{ tab }`: switch to another tab.

### Example: add a "Run tests" button

```json
{
  "side": "left",
  "widget": {
    "title": "Quality",
    "kind": "actions",
    "buttons": [
      {
        "id": "run-tests",
        "label": "Run tests",
        "description": "cargo test in this tab's terminal",
        "tone": "success",
        "action": { "kind": "terminal_input", "text": "cargo test", "submit": true }
      },
      {
        "label": "Fix failures",
        "action": {
          "kind": "agent_task",
          "title": "Fix failing tests",
          "prompt": "Run cargo test, find the failures and fix them.",
          "agent": "opencode",
          "worktree": true
        }
      }
    ]
  }
}
```

### Example: progress + findings dashboard

```json
{
  "side": "right",
  "widget": {
    "title": "Investigation",
    "kind": "list",
    "items": [
      { "label": "Reproduce bug", "badge": "done", "tone": "success" },
      { "label": "Locate regression", "detail": "bisect src/session.rs", "badge": "active", "tone": "accent" }
    ]
  }
}
```

Then update it with `ui_update_widget { side: "right", widget_id: "w-3", body: { "kind": "progress", "value": 60, "label": "Migration" } }`.

## Terminals and tabs

- `tab_create { agent? | command?, title?, cwd?, activate? }` opens a tab.
- `terminal_send { tab?, text, submit? }` types; `terminal_key { key }` sends
  named keys (`enter`, `esc`, `up`, `ctrl-c`, `f1`...).
- `terminal_read { tab?, include_scrollback?, max_lines? }` returns the rendered
  screen text plus `alive`, `exit_code`, `bytes_read`, `idle_ms`.
- `terminal_wait { until: "text"|"regex"|"idle"|"exit", text?, pattern?, idle_ms?, timeout_ms?, fresh? }`
  blocks until the condition holds and returns `{ matched, reason, elapsed_ms, screen }`.
- `terminal_interrupt { tab? }` sends Ctrl+C.
- `tab_select`, `tab_rename`, `tab_close`, `tab_list`.

Typical automation loop:

```json
1. tab_create { "command": "cargo test", "title": "tests", "activate": false }
2. terminal_wait { "tab": "tab-4", "until": "exit", "timeout_ms": 120000 }
3. terminal_read { "tab": "tab-4", "include_scrollback": true, "max_lines": 300 }
```

## Orchestration (Hybrid ACP + PTY, DAG & Verification)

- **Lead / Manager can start stopped roster agents:** `orchestration_start_agent
  { "agent"?: "oa-9" | "opencode" | "Research", "orch_id"?: "orch-1" }` lets the
  room's Lead / Manager relaunch one or all stopped/not-started roster members in
  its own room. Omit `agent` (or pass `"*"`) to start every stopped specialist
  except the caller; running agents are left untouched. Caller identity comes
  from the per-task MCP URL, so the Lead does not need to pass its task id.

- **Dual-plane model:** Konsol drives ACP-capable agents (`opencode acp`,
  `claude-agent-acp`, `codex-acp`) via **ACP** (JSON-RPC over stdio with
  automatic `mcpServers` injection, exact turn completion and permission routing)
  and interactive/legacy CLIs via **PTY** (with automatic MCP config injection
  and `/hooks/event` provider webhooks). Set `runtime: "auto" | "acp" | "pty"`.
- **Per-task MCP identity:** Each task connects to `/mcp?task=<id>&tab=<id>`
  (or `X-Konsol-Task-Id` header), so `task`, `from`, `parent` and `tab` default
  automatically when omitted.
- **Structured task contracts:** `task_create`, `task_orchestrate` and
  `delegate_task` accept:
  - `role`: `"explorer"` (read-only), `"implementer"` (auto in worktree),
    `"reviewer"` (read-only), `"integrator"` (ask user)
  - `scope`: `{ writable: [...], readonly: [...] }`
  - `depends_on`: `["task-1", ...]` — DAG scheduling; task stays `queued` until
    all dependencies finish `done` (cancelled automatically if a dependency fails)
  - `verify_cmd`: shell command run before finalising `done` (e.g. `"cargo test"`);
    failures are fed back automatically up to `max_verify_retries` (default 2)
  - `permission_policy`: `"auto_in_worktree" | "auto_all" | "ask_user" | "read_only"`
    (Auto mode is ON by default in Konsol settings: non-`read_only` permissions
    are auto-approved without prompts; `read_only` stays read-only. Turn Auto
    mode off in Settings to get policy-driven approval prompts.)
- `delegate_task { parent?, title, prompt, agent?, worktree?, role?, scope?, depends_on?, verify_cmd?, permission_policy?, runtime?, wait?, timeout_ms? }`:
  starts a child agent task under `parent` (auto-filled from your per-task MCP URL).
  With `wait: true` blocks until terminal status; with `wait: false` posts the
  structured completion + verification + diff report to the parent's inbox and
  wakes the parent.
- `task_complete { task?, summary, files_changed?, verification?, risks?, followups? }`:
  preferred structured handoff for workers. Triggers `verify_cmd` if configured.
- `task_verify { task?, command? }`: start the verification gate asynchronously (stale results are ignored); poll `task_get`/`task_wait` for the result.
- `permission_list { pending_only? }` & `permission_respond { request_id, decision }`:
  inspect and approve/reject pending ACP permission requests (also rendered as
  clickable sidebar buttons). Agent tasks cannot call `permission_respond`
  themselves; only the user/operator can approve or reject.
- `task_wait { task, timeout_ms? }` blocks until any task reaches a terminal
  status and returns `{ timed_out, status, task, screen_tail }`.
- `task_create` (or `task_orchestrate` with a `tasks` array) starts tracked work:

```json
{
  "tasks": [
    {
      "title": "Add search API",
      "role": "implementer",
      "prompt": "Implement GET /search ...",
      "agent": "claude",
      "worktree": true,
      "scope": { "writable": ["crates/api/**"] },
      "verify_cmd": "cargo test -p api"
    },
    {
      "title": "Review search API",
      "role": "reviewer",
      "prompt": "Review the search API diff and tests.",
      "agent": "codex",
      "depends_on": ["Add search API"]
    }
  ]
}
```

- `worktree: true` creates branch `konsol/<slug>` in a fresh worktree and runs
  the task there, so parallel agents never edit the same checkout.
- Status flow: `queued` (waiting on `depends_on`) -> `starting` -> `working` ->
  `waiting` -> `done`/`failed`/`cancelled`.
- `task_send { task, text, mode? }` sends a follow-up prompt (`auto` / `steer` /
  `queue`). On ACP tasks, follow-ups run directly via `session/prompt`; on PTY
  tasks, queued prompts deliver after `queue_idle_ms`.
- `task_interrupt` sends `session/cancel` (ACP) or Ctrl+C (PTY); `task_cancel`
  supports `cascade: true` (default) to stop running descendants.
- `task_list`, `task_get`, `task_wait` inspect state.

Worktrees and diffs: `worktree_create { name, repo?, base? }`,
`worktree_list`, `worktree_merge { task? | path?, target_branch?, squash?, message?, remove_after? }`,
`worktree_remove { path, force?, delete_branch? }`,
`git_diff { task? | path?, max_chars? }`.

Provider webhooks: `POST /hooks/event?task=<id>` accepts JSON events (such as
Claude Code `Stop` / `Notification` / `PermissionRequest` hooks) to update task
status immediately without idle-timeout guessing. Konsol connects the hooks of
Claude Code, OpenCode v2, Codex and Antigravity itself for the tabs it starts.

## How agents talk to each other

Every agent inside Konsol reaches the same MCP endpoint, and each task tab
receives `KONSOL_MCP_URL`, `KONSOL_TAB_ID` and `KONSOL_TASK_ID` in its
environment. Agent tasks get an automatic footer appended to their prompt
(task id, endpoint and the instructions below) unless `inject_agent_context`
is disabled in the config.

Three channels:

1. **Mailbox** — `message_send { from, to, message, deliver? }` and
   `message_inbox { task, unread_only?, mark_read? }`.
   Workers report with `to: "orchestrator"` (or `to: "*"` to broadcast); the
   lead reads `message_inbox { task: "orchestrator" }`. Messages also appear
   in `konsol_get_state.messages` and the Activity widget. `deliver: true`
   additionally types the message into the recipient's terminal.
2. **Terminal prompts** — `task_send { task, text }` types a follow-up directly
   into a worker's agent TUI; `task_interrupt` sends Ctrl+C.
3. **Observation** — `konsol_get_state`, `terminal_read`, `terminal_wait` and
   `git_diff` let any agent inspect any tab's screen or a task's worktree diff.

A typical lead/worker loop (the lead can be Claude Code, Codex, Antigravity,
OpenCode or another MCP client). Your own task id is in `$KONSOL_TASK_ID` (and
in the orchestration footer of your prompt):

```json
// Lead (running as task-1): delegate children in isolated worktrees
// Option A — fire and forget; results wake you up in your inbox
delegate_task { "parent": "task-1", "title": "API", "prompt": "Implement GET /search", "agent": "codex", "worktree": true }
delegate_task { "parent": "task-1", "title": "UI",  "prompt": "Build the search box", "agent": "antigravity", "worktree": true }

// Option B — wait for the result inside the same tool call
delegate_task { "parent": "task-1", "title": "API", "prompt": "Implement GET /search", "agent": "codex", "worktree": true, "wait": true }

// Lead collects reports, inspects diffs, steers/queues follow-ups
message_inbox { "task": "task-1", "unread_only": true, "mark_read": true }
git_diff { "task": "task-2" }
task_send { "task": "task-2", "text": "Please add pagination to /search", "mode": "queue" }
task_cancel { "task": "task-1", "close_tab": true }   // also stops every descendant

// Worker (codex, task-2): optional explicit reporting (the automatic result
// message is sent even without these)
task_set_status { "task": "task-2", "status": "done", "note": "GET /search implemented" }
message_send { "from": "task-2", "to": "task-1", "message": "API done on branch konsol/api" }
```

Each tab also gets `KONSOL_MCP_URL` in its environment; `Ctrl+B m` inside
Konsol shows the ready-made registration commands for Claude Code, OpenCode,
Codex and the stdio bridge.

## Customizable Action Ribbon (Toolbar)

Between the top tab bar and the terminal/workspace area, Konsol renders a
customizable **Action Ribbon** (`toolbar_get`, `toolbar_upsert_button`,
`toolbar_remove_button`). Buttons can be scoped to `project` (for a directory)
or `global` (universal across all projects). Single-line icons render as a
compact 1-line strip; 2-line ASCII/Unicode TUI art icons automatically switch
the ribbon to 3-line mini-TUI tiles:

```json
// Inspect existing global + project buttons first
toolbar_get { "scope": "all" }

// Add a multi-line TUI art "Run App" button for the active project
toolbar_upsert_button {
  "scope": "project",
  "button": {
    "id": "run-app",
    "label": "Run App",
    "icon": ["╭─▶─╮", "╰───╯"],
    "tone": "success",
    "action": { "kind": "run_command", "title": "Run App", "command": "npm run dev" }
  }
}
```

### Predefined icons

`icon` also accepts any emoji or one of these names:
run, stop, restart, build, test, debug, settings, search, edit, format,
clean, delete, add, file, folder, terminal, database, package, deploy,
branch, commit, push, pull, sync, home, chat, star, warning, rocket, bug,
lab, docker, wrench, key, web, chart, robot, docs.

### Icon-only buttons

Set `"icon_only": true` to render just the plain icon glyph/art (the `label` is
kept as metadata) and use `"kind": "open_dialog"` to open a registered dialog:

```json
toolbar_upsert_button {
  "scope": "global",
  "button": {
    "id": "open-deploy",
    "label": "Deploy",
    "icon": "▶",
    "icon_only": true,
    "action": { "kind": "open_dialog", "dialog_id": "deploy-dialog" }
  }
}
```

## Agent-defined Custom Dialogs

Register a modal dialog with optional text fields and action buttons, then open
it from the toolbar, a sidebar button, or directly. `{{field_id}}` placeholders
in button actions are replaced with the current field values.

```json
ui_register_dialog {
  "id": "deploy-dialog",
  "title": "Deploy Service",
  "body": "Choose an environment and confirm.",
  "fields": [
    { "id": "env", "label": "Environment", "default": "staging" }
  ],
  "buttons": [
    {
      "label": "Deploy",
      "tone": "success",
      "action": {
        "kind": "run_command",
        "title": "Deploy {{env}}",
        "command": "deploy-scripts/deploy.sh {{env}}",
        "activate": true
      }
    }
  ]
}

ui_open_dialog { "dialog_id": "deploy-dialog" }
ui_remove_dialog { "dialog_id": "deploy-dialog" }
```

Dialogs are persisted in state, accept up to 8 fields and 8 buttons, and run
button actions with the dialog's originating tab as context. Agent-owned dialogs
record their creator task/workspace; read-only tasks cannot manage dialogs, an
agent may only update/remove its own dialogs, `permission_respond` is forbidden
in dialog buttons, and opening is refused while another overlay is active or
from a background tab. The focused button shows an action preview; critical
`run_command` actions require an explicit one-shot confirmation. In the dialog
use `Tab`/`Up`/`Down` to move between fields and buttons, type to edit fields,
`Enter` to activate a button, and `Esc` to close.

## Tips

- Prefer explicit ids for buttons you will invoke later (`"id": "deploy"`).
- System widgets (`tasks`, `activity`, `workspace_info`) are live; add custom
  widgets around them instead of duplicating them.
- `notify` is a lightweight way to signal progress to the user.
- All tool failures come back as `isError: true` with a human-readable message.
"#;
