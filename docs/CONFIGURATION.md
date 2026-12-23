# Configuration

Config locations: macOS `~/Library/Application Support/konsol/config.toml`; Linux `~/.config/konsol/config.toml`. Use `konsol config` to print the path, `konsol config show` for defaults, and `konsol doctor` for diagnostics.

## Command line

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

## config.toml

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

## Agent features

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
updates = true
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

## Colors of the terminal

Konsol runs in any terminal on Linux and macOS and sends only colors that it can show: all colors, 256 (older Terminal.app, GNU screen) or 16 (Linux console, which also gets plain borders). If the guess is wrong, for example over SSH, choose yourself in Settings → Terminal colors (`colors` under `[ui]`: `auto`, `truecolor`, `256`, `16`).

## Where Konsol keeps its data

Tasks, worktrees, messages, permissions, ACP session IDs, dialogs, remotes, projects, and toolbars persist atomically to `~/.local/state/konsol/state.json` + `events.jsonl` (text of the editor that is not saved in `unsaved/` next to it); orchestrations persist separately under `~/.konsol/orchestrations/`.
