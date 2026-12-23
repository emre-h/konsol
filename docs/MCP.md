# MCP, agents and permissions

Konsol serves Streamable HTTP MCP at `http://127.0.0.1:7777/mcp` and provider webhooks at `/hooks/event`. Every tab receives `KONSOL=1`, `KONSOL_MCP_URL`, `KONSOL_HOOK_URL`, `KONSOL_TASK_TOKEN`, `KONSOL_TAB_ID`, `KONSOL_TERMINAL_ID`, and `KONSOL_TASK_ID` (when applicable). ACP tasks get `mcpServers` injected in `session/new`; PTY tasks receive provider-specific MCP injection (`--mcp-config`, Codex `-c`, `OPENCODE_CONFIG_CONTENT`, or a per-tab `--add-dir` folder for Antigravity).

`claude`, `opencode`, `codex` and `agy` typed by hand in a local fish, bash or zsh tab get Konsol's MCP server as well, for that session only; no agent configuration is edited. Switch it off with **Settings → Tools in shells**. Terminals that were already open keep the way they were started.

What Konsol sets up for each agent it starts in a terminal. Everything applies to that tab only; your own agent configuration is not edited:

| | Claude Code | OpenCode (v2) | Codex | Antigravity (`agy`) |
|---|---|---|---|---|
| Status reports | HTTP hooks via `--settings` | plugin | `notify` (end of turn only; your own `notify` still runs) | `hooks.json` (turn start and end) |
| Continue a session on restart | `--resume` | `--session` | `codex resume` | `--conversation` |
| Auto mode ON | `--permission-mode auto` | `--auto` | `--approve-for-me` | `--mode auto` |

Flags you put in a preset's `args` win over these, `read_only` tasks never get the Auto mode flag, and a CLI whose `--help` does not list the Auto mode flag is started without it. A restarted agent opens a new session when it runs in a new worktree. In ACP mode the chosen model and effort are set through the session's config options.

External clients can register manually (also shown in `Ctrl+B m`):

```bash
claude mcp add --transport http konsol "$(konsol mcp-url)"
# OpenCode: "mcp": { "konsol": { "type": "remote", "url": "http://127.0.0.1:7777/mcp" } }
# Codex (~/.codex/config.toml): [mcp_servers.konsol] url = "http://127.0.0.1:7777/mcp"
# Stdio-only: command: konsol   args: ["mcp-bridge"]
```

**46 tools** are exposed with per-task identity and tokens. Full schemas and examples are available via the `konsol://help` and `konsol://state` MCP resources.

| Group | Tools |
|---|---|
| State | `konsol_get_state`, `tab_list`, `task_list`, `task_get`, `task_wait`, `worktree_list`, `git_diff` |
| UI & Action Ribbon | `ui_add_widget`, `ui_update_widget`, `ui_remove_widget`, `ui_clear_panel`, `ui_set_panel_title`, `ui_register_dialog`, `ui_remove_dialog`, `ui_open_dialog`, `action_invoke`, `notify`, `toolbar_get`, `toolbar_upsert_button`, `toolbar_remove_button` |
| Tabs & terminals | `tab_create`, `tab_select`, `tab_rename`, `tab_close`, `terminal_send`, `terminal_key`, `terminal_read`, `terminal_wait`, `terminal_interrupt` |
| Orchestration | `task_create`, `task_orchestrate`, `delegate_task`, `task_complete`, `task_verify`, `task_send`, `task_interrupt`, `task_cancel`, `task_set_status` |
| ACP permissions | `permission_list`, `permission_respond` (`allow_once` / `allow_always` / `reject`) |
| Messaging | `message_send`, `message_inbox` |
| Git | `worktree_create`, `worktree_merge`, `worktree_remove` |

## Sidebar widgets & actions

Widget kinds: `text`, `list`, `table`, `key_value`, `progress`, `actions`, `tasks`, `activity`, `workspace_info`, `divider`.

Action kinds: `terminal_input`, `open_tab`, `run_command`, `agent_task`, `notify`, `select_tab`, `permission_respond`, `open_dialog`.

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
        "tone": "success",
        "action": { "kind": "terminal_input", "text": "cargo test", "submit": true }
      }
    ]
  }
}
```

Use `ui_update_widget` to update in place, `ui_remove_widget` to delete, and `ui_clear_panel { keep_system: true }` to keep live system widgets.

## Custom dialog example

```json
{
  "id": "deploy-dialog",
  "title": "Deploy Service",
  "body": "Choose an environment and confirm.",
  "fields": [{ "id": "env", "label": "Environment", "default": "staging" }],
  "buttons": [
    {
      "label": "Deploy",
      "tone": "success",
      "close": true,
      "action": { "kind": "run_command", "title": "Deploy {{env}}", "command": "deploy.sh {{env}}" }
    }
  ]
}
```

Register with `ui_register_dialog`, open with `ui_open_dialog { dialog_id }` or `open_dialog`; remove with `ui_remove_dialog`. In the dialog: `Tab`/`Up`/`Down` move focus, typing edits fields, `Enter` runs the focused button, `Esc` closes. Critical commands require a separate confirmation modal.

## Sidebars and dialogs

Agents add text, lists, tables, key/value cards, progress bars, and clickable action buttons to either sidebar (`ui_add_widget`, `action_invoke`). They can also register modal dialogs (`ui_register_dialog`) with wrapped text, up to 8 fields and 8 action buttons using `{{field_id}}` substitution, then open them with `ui_open_dialog` or a toolbar/sidebar button. Dialog text inputs support paste and placeholders; long dialogs scroll to keep focus visible, and focused buttons show an action preview.

## Orchestration and permissions

- **Task contracts:** `role` (`explorer`, `implementer`, `reviewer`, `integrator`), `scope` (`writable`/`readonly`), `depends_on` DAG scheduling, `verify_cmd` with retries, `permission_policy` (`auto_in_worktree`, `auto_all`, `ask_user`, `read_only`), and `runtime` (`auto`, `acp`, `pty`).
- **Worktrees:** `worktree: true` creates `konsol/<slug>` branches in isolated worktrees; merge with `worktree_merge` (`squash`, `remove_after`).
- **Delegation:** `delegate_task` builds a parent/child tree; structured `task_complete` results return to the parent inbox + wake queue. Mailbox tools support direct, broadcast, and queued messages; `task_send` supports `auto` / `steer` / `queue`; `task_interrupt` cancels active turns.
- **Permissions:** `auto_mode = true` asks only for critical/out-of-scope actions; the approval panel offers **Allow**, **Always Allow** (safe in-bounds only, persisted in `always_allow_rules`), and **Reject**. Read-only tasks cannot spawn PTY children or bypass ACP restrictions, and agents can never approve permissions themselves.

## Security

Custom dialogs are owned by the creating task/workspace; Read-only tasks cannot manage them, agents cannot edit/remove another agent's dialog, `permission_respond` is forbidden in dialog buttons, and `ui_open_dialog` is refused while another overlay is open or from background tabs. Critical commands (`sudo`, `git push`, production publish/deploy, home/root/system deletion, etc.) require explicit approval; dialog `run_command` actions show a confirmation modal instead of running silently. **Auto mode** auto-approves ordinary work while always asking for critical/out-of-scope operations. Always Allow rules persist only for safe in-bounds non-critical requests; `permission_policy = read_only` is enforced first and can never be bypassed.

An example of a prompt for a lead agent: [`examples/orchestrator-prompt.md`](../examples/orchestrator-prompt.md).
