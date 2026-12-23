# Konsol

**A hybrid ACP + PTY + MCP-customisable terminal workspace and coding-agent orchestrator.**

Konsol is a Rust TUI that combines real terminal tabs (shells and interactive agent TUIs) with structured **ACP (Agent Client Protocol)** sessions, per-tab MCP sidebars, and a persistent multi-agent orchestration workspace.

![Konsol workspace](examples/example-ss-1.png)

## Features

- **Clickable TUI workspace** — Tab bar with close buttons, collapsible **Navigation** sidebar (`◀ Navigation` / `▶ Navigation`), Shells, Projects, Remote (SSH/SFTP), and Orchestration sections. The right sidebar stays hidden until MCP widgets or ACP approvals need it, giving full-screen agent TUIs maximum width.
- **Inputs & full-path folder picker** — Every Konsol input field/dialog supports terminal paste plus `Ctrl+V` / `Cmd+V` from the system clipboard. The Folder Picker has an editable top **Path** field that accepts typed or pasted absolute, `~`-relative, or current-folder-relative paths (`Enter` applies them).
- **Deployed Tasks manager & system monitor** — Click **`Deployed tasks: N`** in the top bar to inspect active tasks with status, PID, per-task CPU/RAM (including ACP adapter processes and child trees), total CPU/RAM/free RAM/GPU, and **`[Stop]`** to stop a task and close its tab. The count includes only active tasks. Sampling runs in the background (5 s idle, 2 s while open) and is toggleable via **Settings → System stats**.
- **Agent Usage limits** — A **`Usage`** button sits at the far right of the Action Ribbon by default (hide it from Settings → Usage button, `[ui].show_usage_button`). Opening it shows a scrollable **Agent Usage Limits** dialog for every installed agent preset: Claude (5-hour, weekly, per-model weekly limits, extra usage), Codex (5-hour, weekly, credits) via its local app-server, OpenCode Go local cost estimates plus local session token usage, and a clear status for agents without quota APIs. Usage refreshes in the background (60 s while the dialog is open, `r` to refresh) and shows reset countdowns.
- **Settings** — `Cmd+Shift+P` / `Ctrl+Shift+P` / `Ctrl+B ,` opens Settings: pages at the left (Appearance, Window, Agents, Terminals, Projects, MCP server), their settings at the right and an explanation of the chosen one below. `↑↓` choose, `←→` or `Tab` change the page, `Enter` changes the setting. All changes persist to `config.toml`.
- **Customizable Action Ribbon** — Global and per-project clickable actions with an `i` info icon, `▸ General` / `▸ Project: <name>` scope picker, drag-reorder edit mode, icon-only buttons (`icon_only: true`), 1-line or 3-line TUI-art tiles, and `open_dialog` actions. Managed manually or over MCP with `toolbar_get`, `toolbar_upsert_button`, and `toolbar_remove_button`.
- **MCP-programmable sidebars & custom dialogs** — Agents add text, lists, tables, key/value cards, progress bars, and clickable action buttons to either sidebar (`ui_add_widget`, `action_invoke`). They can also register modal dialogs (`ui_register_dialog`) with wrapped text, up to 8 fields and 8 action buttons using `{{field_id}}` substitution, then open them with `ui_open_dialog` or a toolbar/sidebar button. Dialog text inputs support paste and placeholders; long dialogs scroll to keep focus visible, and focused buttons show an action preview.
- **Security model** — Custom dialogs are owned by the creating task/workspace; Read-only tasks cannot manage them, agents cannot edit/remove another agent's dialog, `permission_respond` is forbidden in dialog buttons, and `ui_open_dialog` is refused while another overlay is open or from background tabs. Critical commands (`sudo`, `git push`, production publish/deploy, home/root/system deletion, etc.) require explicit approval; dialog `run_command` actions show a confirmation modal instead of running silently. **Auto mode** auto-approves ordinary work while always asking for critical/out-of-scope operations. Always Allow rules persist only for safe in-bounds non-critical requests; `permission_policy = read_only` is enforced first and can never be bypassed.
- **Orchestration workspace** — Persistent rooms under `~/.konsol/orchestrations/<id>.json` with roster, canonical workspace, goals, **Run #N** history, **Next Goal** backlog (**Fresh team + summary** or **Keep Lead**), roles (Lead/Manager, Implementation, Research, Planning, Test, Review, Custom), live model/effort discovery, per-agent colors, and PTY/ACP/Auto runtime switching.
- **Agent Comms** — Boxed, sender-colored message stream with live team/target strip and filters, docked composer (`i` to type; messages go to the lead agent by default, click `★ Lead` / `All` or press `Shift+Tab` to switch, `Tab` cycles single agents), broadcast/direct routing, per-recipient read tracking, and queued delivery to unstarted teammates.
- **Structured tasks** — `task_create` / `delegate_task` / `task_orchestrate` with roles, scopes (`readonly`/`writable` path hints), DAG `depends_on` scheduling, worktrees + branch merge (`worktree_merge`, squash/cleanup), `verify_cmd` gates with retry feedback, and structured `task_complete` handoffs.
- **Remote SSH/SFTP** — Save named connections (`~/.konsol/remotes/<id>.json`), edit them from the sidebar or right-click, open interactive `ssh`/`sftp` tabs, and keep failed tabs readable with preserved titles. SFTP IPv6 hosts and optional `-i` identity files are supported.
- **Projects & folder picker** — Recent projects with nested orchestrations, Project Overview screen, hide/delete controls that never touch workspace files, and a macOS-safe `$HOME` folder picker (arrow keys and `Enter` walk through folders, click `Choose` to take the open one, `+ New Folder`, hidden files).
- **Terminal & clipboard** — `vt100` PTY emulation with scrollback, bracketed paste, wheel scrolling, synchronized-output frame coalescing, OSC 0/2 title sync, OSC 52 clipboard forwarding, and drag-to-select copy (native clipboard + OSC 52).
- **Scrollbar** — The right border of shells, agents and chats is a scrollbar to click and drag. Programs that fill the screen scroll by themselves; they get `▲`, `▼` and a grip that turn the mouse wheel. They do not say where they are, so the place of the grip is an estimate. Hold it at the top to keep scrolling.
- **Clipboard history** — The **Clipboard** button beside `+` (`Ctrl+B Y`) lists the last 50 copied texts; choosing one pastes it. It is only kept in memory and can be switched off in Settings.
- **Files and pictures** — Drag files or pictures from the desktop onto a shell, an agent (Claude Code, OpenCode, …) or an ACP chat: shells get quoted paths, agents get attachments. `Ctrl+V` hands a copied picture to the agent in front. When Konsol runs over SSH, files and pictures of your own computer cannot be reached.
- **Waiting agents** — A tab whose agent finished, failed or asks something gets a `!`; `Ctrl+B w` jumps to the next one. While the Konsol window is not focused you also get a desktop notification (a terminal notification over SSH).
- **Search** — `Ctrl+B f` finds tabs, tasks, projects, commands and past Claude Code and Codex conversations, and continues them.
- **Undo a turn** — Konsol records the files of a Git repository before and after each agent turn in private refs (`refs/konsol/checkpoints/`). `Ctrl+B u` shows what would change and puts them back. Commits and the staging area are not touched.
- **Worktree setup** — New worktrees get the project's untracked `.env*` files and can run a setup command that you approve per project (search for "Worktree setup command").
- **Terminals that survive** — On Linux and macOS every terminal runs in a small process of its own. After a crash or a closed window the next Konsol takes over the running shells and agents. Quitting Konsol normally ends them. Other tabs are opened again and agents continue their conversation.
- **Shells of a project** — A button in the action bar runs its command in a new shell, listed under its project in "Shells". The shell stays when the command ends or is stopped with `Ctrl+C`, and the button uses it again: a run that is still going is restarted. Other shells are in "General".
- **State of a button** — A button shows `●` while its command runs, then `✓` or `✗`. Right-click it to restart or stop the command, or to show its shell.
- **Files** — Every project has a "Files" list: folders unfold in place, "Hidden files" shows names that start with a dot, and right-click (or `m`) creates, renames and deletes. A text file opens in the editor, others can be opened with their own program. Settings → File manager hides the lists.
- **Editor** — Works like a graphical editor: click, drag, double-click, `Shift`+arrows, `Ctrl+S`, `Ctrl+Z`, `Ctrl+X/C/V`, find and replace with patterns, colors for about 30 languages and several open files. Text that is not saved survives a crash or restart, and a file that another program changed is not overwritten without asking. There are no multiple cursors and no line wrap.
- **Two windows** — Several Konsols can run at once: each keeps the changes that the others save. Only the first one saves its open tabs.
- **Search and links in a tab** — `Ctrl+B /` searches the whole history of a tab, `Ctrl+B k` lists its web links and `Ctrl+click` opens one.
- **Waiting prompts** — `Ctrl+B i` shows the prompts that wait for a busy agent; send one now or drop it.
- **Worktree cleanup** — `Ctrl+B W` lists worktrees with their state and removes all finished ones at once. Those with uncommitted files are only removed one by one after a warning; branches with commits of their own are kept.
- **Project variables** — Environment variables per project (search for "Project variables"), set for its shells, agents and checks, also in worktrees. Stored unencrypted in `~/.konsol/project-env.json`, which only you can read.
- **Color picker** — Every color setting has a picker with saved colors of your own; Settings can reset the theme.
- **Schedules** — `Ctrl+B s` starts tasks at fixed times while Konsol is open.
- **Agent profiles** — `Ctrl+B e` adds a second Claude Code or Codex account and can hand new tasks to another agent when a plan is used up.
- **GitHub** — `Ctrl+B g` lists pull requests and issues through the `gh` program, starts a task from an issue, sends failed checks to the agent and opens pull requests.
- **Keep awake** — The computer does not go to sleep while an agent works.
- **ACP Plugins installer** — Inspect and install ACP adapters (`opencode`, `claude-agent-acp`, `codex-acp`, `agy`) from Settings → ACP Plugins or `Ctrl+B P`.
- **Persistence** — Tasks, worktrees, messages, permissions, ACP session IDs, dialogs, remotes, projects, and toolbars persist atomically to `~/.local/state/konsol/state.json` + `events.jsonl` (text of the editor that is not saved in `unsaved/` next to it); orchestrations persist separately under `~/.konsol/orchestrations/`.

## Installation

Linux and macOS (x86_64 and arm64), also to update:

```bash
curl -fsSL https://raw.githubusercontent.com/emre-h/konsol/main/install.sh | sh
```

It checks the download and installs to `~/.local/bin` (`KONSOL_BIN` changes that). Debian and Ubuntu (22.04 or newer) can use the package instead:

```bash
curl -fLO "https://github.com/emre-h/konsol/releases/latest/download/konsol-$(dpkg --print-architecture).deb"
sudo apt install "./konsol-$(dpkg --print-architecture).deb"
```

With Homebrew (macOS and Linux):

```bash
brew tap emre-h/konsol https://github.com/emre-h/konsol
brew install emre-h/konsol/konsol
brew upgrade konsol   # later, to update
```

After the start and every 6 hours Konsol asks GitHub for the latest release and offers to install it. It checks the download and replaces its own program where that is; what runs goes on, and the next start uses the new version. With Homebrew, Debian packages and builds from source it only tells how to update. **`↑ version`** in the top bar opens the dialog again. Settings → Window → Updates switches this off; "Updates" in the search (`Ctrl+B f`) looks at once.

### From source

Requirements: Rust (edition 2024, `rustc >= 1.88`) and `git` for worktree orchestration.

```bash
cargo build --release
./target/release/konsol
# or install onto PATH:
cargo install --path crates/konsol
```

Every push to `main` is tested and published as a GitHub release with binaries for Linux and macOS (x86_64 and arm64), see `.github/workflows/release.yml`. Pushes to `development` and pull requests are tested on Linux and macOS (`ci.yml`). macOS binaries are not notarized: run `xattr -d com.apple.quarantine konsol` once after a download with the browser.

Config locations: macOS `~/Library/Application Support/konsol/config.toml`; Linux `~/.config/konsol/config.toml`. Use `konsol config` to print the path, `konsol config show` for defaults, and `konsol doctor` for diagnostics.

### CLI

```bash
konsol                         # start the TUI
konsol -C ~/proj               # initial working directory
konsol -- claude               # open first tab running a command
konsol --mcp-port 7800         # override MCP port
konsol --no-mcp                # disable MCP server
konsol mcp-url                 # print running instance MCP URL
konsol mcp-bridge              # stdio <-> HTTP MCP bridge
konsol config [path|show|init]
konsol state [path|show|clear]
konsol doctor
```

The running instance writes PID, MCP URL, port, and directory to `~/.local/state/konsol/instance.json`.

## Keybindings & Mouse

Prefix key: **`Ctrl+B`**. Press `Esc` to cancel a prefix.

| Key | Action |
|---|---|
| `Cmd+Shift+P` / `Ctrl+Shift+P` / `Ctrl+B ,` | Settings overlay |
| `Ctrl+Esc` / `Ctrl+Q` / `Ctrl+B q` | Quit confirmation |
| `Ctrl+B` `1..9` / `n` / `p` | Switch tab / next / previous |
| `Ctrl+B` `c` / `o` (or `a`) / `t` | New shell / agent picker / quick task wizard |
| `Ctrl+B` `Y` | Clipboard history |
| `Ctrl+B` `/` / `k` / `Ctrl+click` | Search this tab / list its links / open a link |
| `Ctrl+B` `i` / `W` | Waiting prompts / clean up worktrees |
| `Ctrl+B` `v` | Editor (`Ctrl+P` there opens a file) |
| Editor: `Ctrl+S` · `Ctrl+F` / `Ctrl+R` · `Ctrl+G` · `Ctrl+Z` / `Ctrl+Y` · `Ctrl+W` · `Ctrl+PgUp/PgDn` | Save · find / replace · go to line · undo / redo · close · other file |
| Editor: `Alt+↑↓` · `Shift+Alt+↑↓` · `Ctrl+Shift+K` · `Ctrl+/` · `Ctrl+D` · `Ctrl+L` | Move line · copy line · delete line · comment · select word or its next place · select line |
| Files list: `Enter` / `←→` · `.` · `m` | Open, fold · hidden files · menu |
| `Ctrl+B` `x` / `r` | Close active tab / rename tab |
| `Ctrl+B` `h` / `l` / `Tab` | Focus left / right / cycle panels |
| `Ctrl+B` `z` | Zoom center pane |
| `Ctrl+B` `[` `]` / `{` `}` | Shrink / grow sidebars |
| `Ctrl+B` `f` / `w` | Search / next waiting agent |
| `Ctrl+B` `u` / `g` / `s` / `e` | Undo a turn / GitHub / schedules / agent profiles |
| `Ctrl+B` `m` / `P` / `?` | MCP info / ACP Plugins / help |
| `Ctrl+Shift+C` / `Ctrl+B y` | Copy selection or visible pane |
| Sidebars: `↑↓`/`j k`, `Enter`, `PgUp/PgDn`, `Tab`, `Esc` | Select, activate, scroll, switch focus |
| Orchestration: `a` add · `r` role · `m` model · `e` effort · `w` worktree · `v` runtime · `s`/`S` start/stop all · `N` next-goal backlog · `G` start next · `n` rename · `g` goal · `d` remove · `X` delete room | Room and agent controls |
| Center (PTY) | Type, paste, wheel scrollback, drag-to-select copy (`Shift`/`Alt`+drag inside TUI apps) |
| Center (ACP) | Prompt + `Enter` send, `Ctrl+C` cancel, drag copy, `PgUp/PgDn`/wheel scroll |
| Mouse | Tabs & `×`, `+`, `Deployed tasks: N`, `Settings`, `◀ Navigation`, sidebar rows, right-click rename, wheel scroll, drag copy |

`Ctrl+Esc` relies on kitty keyboard protocol support (kitty, Ghostty, WezTerm, iTerm2, foot); `Ctrl+Q` / `Ctrl+B q` opens the same quit dialog elsewhere.

### Terminals

Konsol runs in any terminal on Linux and macOS and sends only colors that it can show: all colors, 256 (older Terminal.app, GNU screen) or 16 (Linux console, which also gets plain borders). If the guess is wrong, for example over SSH, choose yourself in Settings → Terminal colors (`colors` under `[ui]`: `auto`, `truecolor`, `256`, `16`).

## MCP & Agent Integration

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

### Sidebar widgets & actions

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

### Custom dialog example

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

## Orchestration & Permissions

- **Task contracts:** `role` (`explorer`, `implementer`, `reviewer`, `integrator`), `scope` (`writable`/`readonly`), `depends_on` DAG scheduling, `verify_cmd` with retries, `permission_policy` (`auto_in_worktree`, `auto_all`, `ask_user`, `read_only`), and `runtime` (`auto`, `acp`, `pty`).
- **Worktrees:** `worktree: true` creates `konsol/<slug>` branches in isolated worktrees; merge with `worktree_merge` (`squash`, `remove_after`).
- **Delegation:** `delegate_task` builds a parent/child tree; structured `task_complete` results return to the parent inbox + wake queue. Mailbox tools support direct, broadcast, and queued messages; `task_send` supports `auto` / `steer` / `queue`; `task_interrupt` cancels active turns.
- **Permissions:** `auto_mode = true` asks only for critical/out-of-scope actions; the approval panel offers **Allow**, **Always Allow** (safe in-bounds only, persisted in `always_allow_rules`), and **Reject**. Read-only tasks cannot spawn PTY children or bypass ACP restrictions, and agents can never approve permissions themselves.
- **Docs:** See [`examples/orchestrator-prompt.md`](examples/orchestrator-prompt.md), [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md), and [`docs/PROJECT-REPORT.md`](docs/PROJECT-REPORT.md).

## Configuration

Run `konsol config show` for the full generated file. Common settings:

```toml
default_agent = "opencode"
default_runtime = "auto"                  # auto | acp | pty
default_permission_policy = "auto_in_worktree"
auto_mode = true
max_concurrent_tasks = 8                  # working tasks only (idle or blocked in a wait call: not counted); 0 = unlimited, excess waits queued
verify_timeout_secs = 120                 # verify_cmd limit for task gates and merges
scrollback_lines = 5000
always_allow_rules = []

[mcp]
enabled = true
host = "127.0.0.1"
port = 7777

[ui]
accent = "blue"                           # preset or #RRGGBB
nav_color = "#131822"                     # top bar / footer / sidebar (Navigation) background
bg_color = "#0D1017"                      # general app + terminal background
show_system_stats = true
show_usage_button = true                  # far-right Usage button on the Action Ribbon
close_shell_on_exit = true
close_task_tabs_on_exit = false

[agents.claude]
command = "claude"
runtime = "auto"
acp_command = "claude-agent-acp"
mcp_inject = "claude_config"

[agents.opencode]
command = "opencode"
runtime = "auto"
acp_command = "opencode"
acp_args = ["acp"]
mcp_inject = "open_code_env"
```

Built-in presets include `shell`, `claude`, `codex`, `opencode`, and `antigravity`; add custom presets under `[agents.<name>]`.

### Agent features

Each of these is on by default and has a switch in Settings:

```toml
[features]
notifications = true
keep_awake = true
env_files = true
worktree_setup = true
checkpoints = true
restore_tabs = true
schedules = true
file_manager = true
keep_terminals = true
shell_tools = true
clipboard_history = true
```

A profile is a normal agent entry with a `base` and its own environment:

```toml
[agents.claude-work]
command = "claude"
base = "claude"
env = { CLAUDE_CONFIG_DIR = "/home/me/.konsol/profiles/claude-work" }

[agents.claude]
command = "claude"
fallback = "claude-work"   # new tasks only, when the plan is used up
```

## Architecture

```
crates/
  konsol-core/   domain models, UI/task/permission schemas, AppCommand + CommandBus (zero I/O)
  konsol-term/   portable-pty + vt100 emulator, TerminalHandle, key encoder
  konsol-acp/    ACP JSON-RPC client: initialize, session/new+load, prompts, permissions, scoped fs
  konsol-mcp/    Axum MCP server, hooks webhook, caller identity, stdio bridge, konsol://help
  konsol-ui/     pure ratatui renderer: ScreenModel -> draw -> UiHits
  konsol/        binary: CLI, config, persistence, single-owner App, orchestration, worktrees, MCP bridge
```

All mutations flow through the single-owner `App` loop; MCP/webhooks/ACP workers communicate via `CommandBus` or typed channels. Extension points: `WidgetBody` + `panel_lines.rs`, `ActionSpec` + `App::prepare_action`, and `AppCommand` + `commands.rs`/`dispatch.rs`/`tools.rs`.

## Testing

```bash
cargo test --workspace                                 # 159 unit & integration tests
cargo clippy --workspace --all-targets -- -D warnings  # 0 warnings
cargo build --release
```

Coverage includes widget/action validation, PTY I/O and terminal rendering, ACP handshake/permissions/scoped fs, MCP auth/ownership/hooks, custom dialog security and critical confirmations, system stats parsing, task manager interactions, worktrees/merge/DAG/verify gates, orchestration Comms/routing/backlog persistence, overlay scrolling/hit-testing, and CLI/config parsing.

## Known Limitations

- Notifications outside of Konsol need a terminal that reports focus; tmux does so only with `focus-events on`.
- Keep awake may also refuse a manual suspend while agents work. Closing the lid still suspends most laptops.
- Checkpoints skip files over 10 MB and ignored files, and are kept for 30 days, at most 100 per folder. A prompt typed directly into Codex has only the checkpoint after the turn.
- Schedules run only while Konsol is open; a start missed by more than an hour is skipped.
- Two running Konsol instances share one state file; the last one to save wins.

- Terminals without a Konsol end after 24 hours. ACP agents end with Konsol and are resumed through their session. After a crash an agent can only reach Konsol's tools if the MCP port is the same. There is no remote attach.
- Full-screen programs keep their own history, so `Ctrl+B /` only finds what they show. Hidden (OSC 8) link targets are not recognized.
- ACP `session/load` resume depends on the adapter advertising `loadSession`.
- Cross-machine agent delegation is out of scope; Konsol focuses on local repository/worktree orchestration.
- CLI binary and ACP adapter names are configurable in `config.toml`.

## License

Copyright (C) 2026 Emre Harbutoğlu and contributors.

Konsol is free software under the [GNU Affero General Public License, version 3](LICENSE) (`AGPL-3.0-only`). It comes without any warranty. Releases up to v0.1.2 were marked as MIT.
