# Konsol

**A hybrid ACP + PTY + MCP-customisable terminal workspace and coding-agent orchestrator.**

Konsol is a Rust TUI where every tab pairs a real PTY (your shell or an interactive coding-agent TUI) or a structured **ACP (Agent Client Protocol)** session transcript in the centre with **left and right sidebars shaped live by agents over MCP**.

```
 konsol  1 ● konsol ×  2 ● Lead shell ×   +        CPU 12% · RAM 10.1G/16.0G (free 5.9G) · GPU 7%  [Deployed tasks: 1] [Settings]
 ╭─▶─╮ Run App (project)   [▶ Ping]                                               [ + Action ]
╭────────────────────────╮╭ ● Lead shell · Lead shell ────────────────────────── ready ╮
│▍ Shells                ││ ...                                                        │
│  ▸ konsol            × ││                                                            │
│  + New shell           ││                                                            │
│                        ││                                                            │
│▍ Projects              ││                                                            │
│  ▸ spacecraft          ││                                                            │
│    ● Spacecraft (2/2)× ││                                                            │
│  + New                 ││                                                            │
│  ≡ List                ││                                                            │
╰────────────────────────╯╰────────────────────────────────────────────────────────────╯
  Click tabs · × closes · Drag copies · Cmd+Shift+P settings · Ctrl+B menu · Ctrl+Esc quit
```

- **Clean, clickable TUI:** Top tab bar with `×` close buttons, a clickable **`Deployed tasks: N`** chip that opens the task manager, compact total CPU/RAM/GPU/free-RAM stats, and **`Settings`**; a **customizable Action Ribbon** between the top tab bar and the terminal/workspace area; and a collapsible left **Navigation** sidebar (`◀ Navigation` in its header) with **Shells** (user-opened terminals + `+ New shell`), **Projects**, **Remote**, and **Orchestration** sections. By default the right sidebar stays hidden so shells and full-screen agent TUIs (OpenCode, Claude Code, Codex) get full horizontal width, and opens automatically when MCP widgets or ACP approvals are added. Right-click any shell tab, project, or orchestration to rename it; custom-unnamed shells automatically track the active folder name (`OSC 7`) or terminal/agent session title (`OSC 0/2`).
- **Deployed Tasks Manager & System Monitor:** Click **`Deployed tasks: N`** in the top bar to open a live task manager listing every deployed/running task with status, PID, per-task **CPU %** and **RAM (RSS)** (including child processes), plus total CPU, RAM usage/free RAM, and GPU utilization. Press **`↑↓`** to select, **`Enter`** to open the task's tab, **`x`/`Delete`** or click **`[Stop]`** to stop the task and close/kill its tab, **`r`** to refresh, and **`Esc`** to close. Stats are collected cross-platform (macOS/Linux/Windows best-effort) in the background every two seconds. Controlled by **Settings → System stats** (`[ui].show_system_stats` in `config.toml`, default **ON**).
- **Settings, Theme Accent & Live Server Port (`Cmd+Shift+P` / `Ctrl+Shift+P` / `Ctrl+B ,`):** Opens the **Settings** dialog showing the current Konsol version (`v0.1.0`), config path, live **Theme Accent** picker (8 presets: `Blue`, `Cyan`, `Green`, `Orange`, `Purple`, `Rose`, `Amber`, `Mono` plus custom `#RRGGBB` hex input, persisted in `config.toml` `[ui].accent` to recolor borders, focus highlights, and active indicators), **Auto mode**, **System stats** toggle (default ON: top-bar totals plus per-task CPU/RAM), **MCP & Hooks Server** controls (enable/disable and port editor — changing the port or toggling automatically saves `config.toml`, gracefully restarts the HTTP server on the new port, and updates `instance.json`), and a direct **`ACP Plugins`** entry to open the adapter manager (top-bar Plugins button removed).
- **Customizable Action Ribbon (Global + Per-Project, MCP & Manual):** A dedicated bar between the top tab strip and the terminal area where both users (`[ + Add Action ]` / Project Overview) and agents over MCP (`toolbar_get`, `toolbar_upsert_button`, `toolbar_remove_button`) can inspect the layout and place clickable action buttons (e.g., Run App, Test, Build, Open Tab, Notify, Custom Dialog). The far-left **`i`** information icon explains the ribbon, followed by the scope chip **`▸ General`** or **`▸ Project: <name>`** which opens a picker to switch between General and any project, with every add/edit/delete/reorder persisted per scope. The far-right **`✎`** icon toggles Action Bar edit mode: drag buttons to reorder, click a button to edit it, press **`×`** on a button to delete it, and **`Esc`** exits edit mode. Supports both **Global** (`~/.konsol/toolbar.json`) and **Project** (`~/.konsol/projects/<id>.json`) scopes, **icon-only buttons** (`icon_only: true`: plain icon glyph/art rendered without label text, editable in the button editor or via MCP), **dynamically expands from 1 line to 3-line mini-TUI tiles** for 2-line icons, and **`open_dialog`** actions that open agent-defined custom dialogs.
- **Remote (SSH & SFTP) sidebar section:** Independent of Projects and Shells, the left sidebar now has a **Remote** section with separate **SSH** and **SFTP** lists. Use **`+ New SSH`** / **`+ New SFTP`** to save named connections (name, host, optional user, port), click a saved connection to open an interactive `ssh` / `sftp` terminal tab in the current workspace, and use the per-row **`×`** control to remove it. Right-click a saved remote to edit its name, host, user, port or SSH/SFTP type; removal asks for confirmation. Remote tabs keep their saved title and stay open on connection errors so failures remain readable, and SFTP IPv6 hosts are bracketed automatically. Connections are persisted under `~/.konsol/remotes/<id>.json`, merged with the state snapshot, and survive restarts.
- **Projects Hierarchy, Overview & macOS-Safe Folder Picker:** Clicking **`+ New`** under **Projects** opens a directory picker starting at `$HOME` with **`Go`**, **`Choose`**, **`+ New Folder`**, and hidden-file toggle (`.`). Directory reads stay strictly single-level and handle macOS `PermissionDenied` folders cleanly without hanging or triggering unsolicited permission cascades. The sidebar always shows the **4 most recently opened visible projects** with each project's orchestrations indented 2 spaces underneath; each project row provides **`-`** (hide from sidebar while keeping it accessible and restorable in **`≡ List`**) and **`×`** (safe `"delete"` confirmation dialog removing it from Konsol only — never touching files on disk). Clicking a project opens its dedicated **Project Overview** screen (git branch, path, `[ + New Orchestration ]`, `[ Open Shell ]`, `[ + Action Button ]`, `[ Rename ]`, `[ Remove ]`, orchestration list, and interactive Action Ribbon manager).
- **Per-Agent Colors & Comms Color Coding:** Built-in brand defaults (`claude` orange, `antigravity` purple, `codex` cyan, `opencode` green) with an interactive per-agent color picker (`k` or click color swatch) that tints messages in the **Agent Comms** timeline.
- **Native Text Selection & Clipboard Copy (Shells, OpenCode & Orchestration):** Drag with the mouse anywhere in the center pane (Shell, ACP Transcript, or Orchestration screens) to highlight and auto-copy to the OS clipboard (`pbcopy` on macOS; `wl-copy`/`xclip`/`xsel` on Linux) + host `OSC 52`. Inside mouse-capturing TUIs like OpenCode or vim, hold **`Shift` (or `Alt`) + drag** to select directly, or let the child TUI copy via `OSC 52` (which Konsol forwards straight to the system clipboard). Press **`Ctrl+Shift+C`** or **`Ctrl+B y`** to copy the active selection (or visible pane text).
- **One-Click ACP Adapter Installer (Settings → ACP Plugins / `Ctrl+B P`):** Open **Settings → ACP Plugins** (or press `Ctrl+B P`) to inspect installed ACP adapters (`opencode`, `claude-agent-acp`, `codex-acp`, `agy`) and install missing npm-based adapters (`opencode-ai`, `@agentclientprotocol/claude-agent-acp`, `@agentclientprotocol/codex-acp`) in the background with live PATH detection (`r` to refresh).
- **Dedicated per-Orchestration workspace UI (universal `~/.konsol/orchestrations/`):** Clicking `+ New` under **Orchestration** creates a named Orchestration room (e.g. `Spacecraft`) saved universally under `~/.konsol/orchestrations/<id>.json` (overrideable via `KONSOL_HOME`) with its canonical workspace path (`cwd`), goal, and agent roster. Launching Konsol from *any* directory loads all saved orchestrations and always resumes/runs each orchestration's agents and `[ Open Shell ]` (`c`) in that orchestration's original workspace directory:
  - **Live statistics:** Running, waiting, done, failed, and ready agent counts, elapsed time, worktree count, messages, pending approvals, verification pass rate, and live output bytes.
  - **Persistent Team, Run #N & Next Goal Backlog:** A room keeps its roster across goals: **`+ Next Goal`** (`N`) queues upcoming goals in the room's persisted Backlog, and **`Start Next`** (`G`) advances the room to **Run #2, Run #3...** with a one-click choice between **Fresh team + summary** (clean context/worktrees for the same roster, previous run's results injected as a handoff summary; closes all tabs from the previous run including delegated child tabs) or **Keep Lead** (sends the next goal as a follow-up to the live team and clears stale completion/verification state). Queued backlog items can be edited by clicking them or removed with the per-item `×` control. Each run summary is persisted in `run_history` (latest 20) in `~/.konsol/orchestrations/<id>.json` so continuity survives restarts, and the Next Goal dialog shows up to 5 wrapped summary lines. A failed launch (no agents, or a Lead-driven room without a Lead) never consumes the queued goal. When the current run has finished, Overview shows a compact completion strip with `[ Follow-up ]` (opens the live Lead tab or Agent Comms composer) and `[ Start Next ]` / `[ + Next Goal ]`. Follow-ups within the same goal continue via Agent Comms or `task_send` (`auto|steer|queue`).
  - **`[ + Add Agent ]` roster & safe deletion:** Click `[ + Add Agent ]` (or press `a`) to add `opencode`, `claude`, `codex`, `antigravity`, or any configured preset. Launch individually (`Start` / `Open Tab`) or together (`Start All` / `Stop All`), open a shell directly in the orchestration's workspace via `[ Open Shell ]` (`c`), or remove an orchestration from Konsol via `[ Delete ]` (`X`) with a confirmation dialog that explicitly preserves your project folder and files on disk.
  - **Per-agent `Task & Role` picker (6 presets + Custom):** Click `Task & Role:` on any agent card (or press `r`) to pick from **Lead / Manager** (optional coordinator that automatically receives the live team roster & MCP coordination instructions), **Implementation**, **Research**, **Planning**, **Test**, **Review**, or **`+ Custom...`** (custom title + full agent instructions/description). Editable both before and while running.
  - **Per-agent `Model` & `Effort` pickers (live discovery + search across all 4 CLIs):** Dedicated responsive card row (`Model:` / `Effort:`) navigable by keyboard (`↑↓←→` / `Tab` + `Enter`, or `m` / `e`) and mouse. Models are discovered dynamically in the background from each CLI's native source — **`opencode models`**, **`~/.codex/models_cache.json`**, **`agy models`**, and **Claude Code dynamic aliases (`opus`, `sonnet`, `haiku`, `opusplan`, `opus[1m]`, `sonnet[1m]`, `best`) + `~/.claude/settings.json`** — with live type-to-filter search, `Ctrl+R` refresh, and `+ Custom model...`. Translated natively to each CLI (`claude --model ... --effort ...`, `codex -m ... -c model_reasoning_effort="..."`, `OPENCODE_CONFIG_CONTENT` `model` + `--standalone` for OpenCode, `agy --model ... --effort ...`).
  - **Per-agent `PTY / ACP / Auto` runtime toggle (`v` or click `[pty]`/`[acp]`/`[auto]`):** Switch any agent between interactive TUI (PTY) and structured JSON-RPC (ACP) directly on its Orchestration card.
  - **Dedicated Agent Comms UI (`[ Agent Comms ]` tab / `C` key) & live team routing:** Every member launched in an orchestration receives the live Team Roster + MCP messaging protocol. Teammates can message each other by `task_id`, agent name (`"claude"`, `"opencode"`), role title (`"Research"`, `"Implementation"`), or orchestration broadcast (`to: "<orch_id>"`) with per-recipient read tracking (`read_by`). Messages sent to unstarted orchestration teammates are queued and delivered automatically once that teammate starts. The **Agent Comms** tab displays every inter-agent exchange, broadcast, and completion handoff live inside per-agent bordered message boxes (colored by sender), with a docked bottom **Composer** (`Tab` target, `i` compose, `Enter` deliver directly to live agent terminals).
  - **Interactive Trust & Startup Guard:** Before injecting an orchestration prompt into a PTY agent, Konsol scans the bottom terminal lines for workspace trust or setup/login dialogs (Claude Code's `"Do you trust the files in this folder?"`, Codex trust prompts, etc.). If detected, prompt injection pauses automatically with a clear toast & status note until you approve in the tab (or reports a timeout after 300 s), then delivers the prompt cleanly once the CLI is ready.
- **Crisp TUI-in-TUI rendering:** PTYs spawn at the exact centre pane dimensions (eliminating initial resize banner tearing), handle `vt100` callbacks (OSC 0/2 title sync, OSC 52 clipboard forwarding, CSI/OSC capability & color queries, DECCKM cursor keys, SGR mouse forwarding), coalesce Synchronized Output (`CSI ? 2026 h` … `CSI ? 2026 l`) frames atomically even when split across reads, and align column advancement via `unicode_width` so Unicode block logos and wide glyphs in OpenCode, Claude Code, and Codex render cleanly without phantom gaps.
- **Tab closing policy:** Every tab has `×` (top bar + left nav). User shells close automatically on `exit`/`Ctrl+D` (`close_shell_on_exit = true`). Orchestration task tabs stay open for inspection (`close_task_tabs_on_exit = false`), keeping their `✓`/`✗` status until closed with `×`. Closing the last tab opens a fresh shell.
- **Quit:** `Ctrl+Esc`, `Ctrl+Q`, or `Ctrl+B q` opens a **"Quit Konsol?"** confirmation dialog (`[ OK ]` / `[ Cancel ]`, navigable by keyboard or mouse). Confirming cleanly terminates all open shells, PTY process groups, and ACP agent subprocesses.
- **Hybrid Dual-Plane Architecture (ACP + PTY + MCP):**
  - **ACP (Konsol → Agent control plane):** Drives ACP-capable agents (`opencode acp`, `claude-agent-acp`, `codex-acp`) over JSON-RPC 2.0 stdio (`konsol-acp`). Automatically injects Konsol's per-task MCP server in `session/new` (`mcpServers`), sends prompts deterministically via `session/prompt` (no `startup_delay_ms` guessing), routes `session/request_permission` through Konsol's policy engine and clickable sidebar approval buttons, and resumes prior sessions via `session/load` when restarting an ACP orchestration agent (falling back to `session/new` if the adapter does not advertise `loadSession`).
  - **PTY (Interactive terminal plane):** Full `vt100` emulator for interactive CLI TUIs and shells, with automatic MCP injection (`--mcp-config`, `-c mcp_servers.konsol.url=...`, `OPENCODE_CONFIG_CONTENT`, Antigravity `mcp_config.json` upsert), optional `ready_pattern` prompt detection, and a `/hooks/event` provider webhook endpoint.
  - **MCP (Agent → Konsol tool & UI plane):** All agents connect to the same MCP endpoint with per-task identity and an unguessable per-task token (`/mcp?task=<id>&tab=<id>&token=<tok>` or `X-Konsol-Task-Id` + `X-Konsol-Token`), automatically filling `task`, `from`, `parent`, and `tab` arguments while preventing tasks from mutating unrelated tasks or spoofing `message_send.from`.
- **MCP-programmable sidebars & custom dialogs:** Agents add text, lists, tables, progress bars, key/value cards, and clickable **action buttons** to either sidebar with `ui_add_widget` and invoke them with `action_invoke`. Buttons can type into terminals (`terminal_input`), open tabs, start tracked command/agent tasks in worktrees, show toasts, switch tabs, open agent-defined dialogs (`open_dialog`), or approve/reject ACP permissions (`permission_respond`). Agents can also register modal **custom dialogs** (`ui_register_dialog`) with wrapped body text, up to 8 text input fields, and up to 8 action buttons whose actions run with `{{field_id}}` substitution, then open them via `ui_open_dialog` or a toolbar/sidebar button. Dialog definitions persist across restarts (`custom_dialogs` in state) and are managed with `ui_remove_dialog`. Read-only tasks cannot manage dialogs; agent-created dialogs carry owner/workspace metadata, can only be updated/removed by their creator, cannot carry `permission_respond` actions, and cannot hijack the screen while another overlay is open or from a background tab. The dialog title marks agent ownership (`Agent Dialog · <task_id>`), the focused button shows an action preview with substituted values, and critical `run_command` actions open an explicit one-shot confirmation instead of running silently.
- **Structured Orchestration (Roles, Scope, DAG & Verification Gates):** Run parallel agent tasks via `task_create` / `task_orchestrate` / **`delegate_task`**, optionally isolated in dedicated **git worktrees + `konsol/<slug>` branches**. Task contracts support `role` (`explorer`/`implementer`/`reviewer`/`integrator`), `scope` (`writable`/`readonly`), **`depends_on`** (DAG dependency scheduler), **`verify_cmd`** (automatic verification gate with retry feedback on failure), `permission_policy`, and `runtime` (`auto`/`acp`/`pty`). Workers submit structured handoffs with `task_complete`, and branches merge cleanly via `worktree_merge`.
- **Work styles — Parallel vs Lead-driven:** Every orchestration room has a clickable `Style:` chip (or press `t` in the room) that switches between **Parallel** (classic roster behavior) and **Lead-driven**. In Lead-driven mode the first added agent becomes the **Lead / Manager**; `Start Lead` launches only the Lead and immediately opens its live chat tab (ACP structured transcript + prompt box, or the agent's PTY TUI). The Lead receives a Lead-driven coordination prompt (plan → `delegate_task` children with `wait`/async → review/test → `git_diff`/`worktree_merge` → `task_complete`); the room's dashboard lists delegated children/grandchildren live with their status, branch and clickable rows that open the child's tab, and Agent Comms includes all Lead↔child traffic. Other roster members act as optional specialists the Lead can call, not auto-started workers. The Lead can also launch any stopped or not-yet-started roster specialist directly with the `orchestration_start_agent` MCP tool (omit `agent` to start all stopped specialists, or pass an agent id / preset name / role title); only the room's Lead / Manager role is authorized to do this, and running teammates are left untouched.
- **Persistence:** Orchestration workspaces (including their canonical `cwd`, roles, custom instructions, models, and effort levels) are saved universally to `~/.konsol/orchestrations/<id>.json` (`$KONSOL_HOME/orchestrations`). Transient session tasks, worktrees, messages, activity, permission history, and ACP `session_id`s are persisted atomically to `~/.local/state/konsol/state.json` + append-only `events.jsonl` (`konsol state [path|show|clear]`).
- **Agent-to-agent collaboration:** Star topology through Konsol's MCP server — `delegate_task`, `task_complete`, `task_verify`, `permission_list` / `permission_respond`, `message_send` / `message_inbox`, `task_send` (`auto`/`steer`/`queue`), `terminal_read` / `terminal_wait` / `git_diff` / `worktree_merge`.
- **Real terminal & ACP transcript:** `vt100` emulator with full colour, cursor, scrollback, mouse wheel, and bracketed paste for PTY tabs; structured transcript (`Prompt`, `Thought`, `Agent`, `ToolCall`, `Permission`) + live bottom prompt input box for ACP tabs.
- **Stdio bridge:** `konsol mcp-bridge` for stdio-only MCP clients.

---

## Installation

Requirements: current Rust toolchain (edition 2024, `rustc >= 1.88`) and `git` for worktree orchestration.

```bash
cd konsol
cargo build --release
./target/release/konsol            # launch the TUI (opens a shell in the current directory)
# or install onto PATH:
cargo install --path crates/konsol
```

On first run, Konsol writes a default configuration file:

- macOS: `~/Library/Application Support/konsol/config.toml`
- Linux: `~/.config/konsol/config.toml`
- Inspect path: `konsol config` · show config: `konsol config show` · diagnostics: `konsol doctor`

### Command-line interface

```bash
konsol                         # start TUI
konsol -C ~/proj               # set initial working directory
konsol -- claude               # open first tab running a command directly (claude, opencode, codex, antigravity...)
konsol --mcp-port 7800         # override MCP port (tries next 20 ports if busy, then OS-assigned)
konsol --no-mcp                # start without the MCP server
konsol mcp-url                 # print the running instance's MCP URL
konsol mcp-bridge              # stdio <-> HTTP MCP bridge to the running instance
konsol config [path|show|init]
konsol state [path|show|clear] # inspect or clear persisted tasks/sessions
konsol doctor                  # check git, shell, ACP adapters, and MCP configuration
```

The running instance writes its PID, MCP URL, port, and directory to `~/.local/state/konsol/instance.json` (or `$KONSOL_STATE_DIR`). Persistent state lives in `state.json` + `events.jsonl`, and logs go to `konsol.log`.

---

## Keybindings & Mouse

Prefix key: **`Ctrl+B`** (tmux-style). Available prefix shortcuts appear in the status bar; press `Esc` to cancel.

| Key | Action |
|---|---|
| `Cmd+Shift+P` / `Ctrl+Shift+P` / `Ctrl+B ,` | Open the Settings dialog (Theme accent, Auto mode, System stats, MCP server, ACP Plugins) |
| `Ctrl+Esc` / `Ctrl+Q` | Open the Quit confirmation dialog (`OK` / `Cancel`) from anywhere |
| `Ctrl+B` `1..9` / `n` / `p` | Switch to tab / next / previous |
| `Ctrl+B` `c` | Open a new shell tab |
| `Ctrl+B` `o` (or `a`) | Agent picker: open an agent in a new tab |
| `Ctrl+B` `t` | Quick single-agent task wizard |
| `Ctrl+B` `x` | Close active tab (opens a fresh shell if it was the last tab) |
| `Ctrl+B` `r` | Rename active tab |
| `Ctrl+B` `h` / `l` / `Tab` | Focus left panel / right panel / cycle focus (left → center → right) |
| `Ctrl+B` `z` | Zoom center pane (hide sidebars) |
| `Ctrl+B` `[` `]` / `{` `}` | Shrink / grow left or right sidebar width |
| `Ctrl+B` `m` / `P` / `?` / `q` | MCP info overlay / ACP Plugins installer / help / quit |
| `Ctrl+Shift+C` / `Ctrl+B` `y` | Copy active text selection (or visible pane text) to OS clipboard |
| Sidebars: `↑↓` or `j k`, `Enter` | Select and activate shell, task, `+ New`, or action button |
| Sidebars: `PgUp/PgDn`, `Home/End`, `Tab`, `Esc` | Scroll, switch focus, return to center |
| Orchestration workspace | `a` add agent · `↑↓←→` navigate · `r` Task & Role · `m` Model · `e` Effort · `w` Worktree · `v` PTY/ACP · `Enter` start/open · `s`/`S` start/stop all · `N` queue next goal · `G` start next goal (Fresh+Summary / Keep Lead) · `n` rename · `g` edit goal · `d` remove (confirms if running) · `X` delete orchestration |
| Center (PTY) | Typing, paste (bracketed when supported), drag-to-select copy (`Shift`/`Alt`+drag inside mouse-capturing TUIs), wheel scrollback |
| Center (ACP) | Type follow-up prompt + `Enter` to send `session/prompt`, `Ctrl+C` to send `session/cancel`, drag-to-select copy, `PgUp/PgDn`/wheel to scroll |
| Mouse | Click top tabs & `×`, `+`, `Deployed tasks: N`, `Settings`, `◀ Navigation`, left nav rows & `×`, right-click shells/orchestrations to rename, drag center pane to copy, wheel scrolls panels, terminals, and transcripts |

> `Ctrl+Esc` detection relies on the terminal supporting the kitty keyboard protocol (kitty, Ghostty, WezTerm, iTerm2, foot…). Konsol enables `DISAMBIGUATE_ESCAPE_CODES` on startup; in terminals that swallow `Ctrl+Esc`, **`Ctrl+Q`** or **`Ctrl+B q`** opens the exact same confirmation dialog everywhere.

---

## MCP, ACP & Webhooks: Connecting Agents

While Konsol is open, the MCP server listens on `http://127.0.0.1:7777/mcp` (Streamable HTTP, stateless JSON responses) and the provider webhook endpoint listens on `http://127.0.0.1:7777/hooks/event`. Every tab receives per-session environment variables:

- `KONSOL=1`, `KONSOL_MCP_URL` (`.../mcp?task=<id>&tab=<id>&token=<tok>`), `KONSOL_HOOK_URL` (`.../hooks/event?task=<id>&tab=<id>&token=<tok>`), `KONSOL_TASK_TOKEN`, `KONSOL_TAB_ID`, `KONSOL_TERMINAL_ID`, and `KONSOL_TASK_ID` (on task tabs).
- **Automatic MCP injection:**
  - **ACP tasks:** `session/new` automatically passes Konsol's per-task HTTP MCP server (including `X-Konsol-Task-Id`) in `mcpServers`.
  - **PTY tasks:** According to `mcp_inject` on the preset, Konsol passes `--mcp-config <tmp.json>` for Claude Code, `-c mcp_servers.konsol.url="..."` for Codex, `OPENCODE_CONFIG_CONTENT` for OpenCode, or safely upserts `mcpServers.konsol` in `~/.gemini/config/mcp_config.json` for Antigravity (`agy`).

For external clients that require manual registration, `Ctrl+B m` displays ready-to-copy commands:

```bash
# Claude Code
claude mcp add --transport http konsol "$(konsol mcp-url)"

# OpenCode — in opencode.json:
# "mcp": { "konsol": { "type": "remote", "url": "http://127.0.0.1:7777/mcp" } }

# Codex — in ~/.codex/config.toml:
# [mcp_servers.konsol]
# url = "http://127.0.0.1:7777/mcp"

# Provider webhook (for Claude Code Stop / Notification / PermissionRequest hooks):
# POST http://127.0.0.1:7777/hooks/event?task=$KONSOL_TASK_ID

# Stdio-only MCP clients:
# command: konsol   args: ["mcp-bridge"]
```

Every connected agent gets access to **46 tools**. When connected via the per-task URL (`/mcp?task=<id>&tab=<id>`), `task`, `from`, `parent`, and `tab` are resolved automatically when omitted. Full schemas and examples are also exposed as MCP resources: `konsol://help` and `konsol://state`.

### Tools (46)

| Group | Tools |
|---|---|
| State | `konsol_get_state`, `tab_list`, `task_list`, `task_get`, `task_wait`, `worktree_list`, `git_diff` |
| UI & Action Ribbon | `ui_add_widget`, `ui_update_widget`, `ui_remove_widget`, `ui_clear_panel`, `ui_set_panel_title`, **`ui_register_dialog`**, **`ui_remove_dialog`**, **`ui_open_dialog`**, `action_invoke`, `notify`, **`toolbar_get`**, **`toolbar_upsert_button`**, **`toolbar_remove_button`** |
| Tabs & terminals | `tab_create`, `tab_select`, `tab_rename`, `tab_close`, `terminal_send`, `terminal_key`, `terminal_read`, `terminal_wait`, `terminal_interrupt` |
| Orchestration | `task_create`, `task_orchestrate`, **`delegate_task`**, **`task_complete`**, **`task_verify`**, `task_send` (`mode: auto/steer/queue`), `task_interrupt`, `task_cancel` (`cascade`), `task_set_status` |
| ACP permissions | **`permission_list`**, **`permission_respond`** (`allow_once` / `allow_always` / `reject`) |
| Messaging | `message_send`, `message_inbox` |
| Git | `worktree_create`, **`worktree_merge`** (`squash`, `remove_after`), `worktree_remove` |

---

## Programming the Sidebars over MCP

Each tab's `left` and `right` panels hold an ordered list of declarative **widgets**. On the left panel, the fixed navigation (`Shells` + `Orchestration` + `+ New`) always renders at the top, and custom widgets appear below it. By default, the right panel stays collapsed so shells and agent TUIs get full width, and opens automatically whenever an agent adds right-panel widgets or an ACP permission approval arrives.

| `kind` | Fields | Purpose |
|---|---|---|
| `text` | `text` | Markdown-lite: `#`/`##`, `-` bullets, `**bold**`, `` `code` `` |
| `list` | `items: [{label, detail?, badge?, tone?}]` | Steps, checklists, findings |
| `table` | `columns`, `rows` | Automatically falls back to key/value layout in narrow sidebars |
| `key_value` | `pairs: [{key, value}]` | Fact cards |
| `progress` | `value` (0–100), `label?`, `detail?`, `tone?` | Progress bar |
| `actions` | `buttons: [{label, id?, description?, tone?, action}]` | Clickable action buttons |
| `tasks` | — | System widget: live task list |
| `activity` | `limit?` | System widget: recent events |
| `workspace_info` | — | System widget: tab/workspace/MCP summary |
| `divider` | — | Horizontal divider |

Tones: `neutral`, `accent`, `success`, `warning`, `danger`, `info`, `muted`.

### Button actions (`action.kind`)

| `kind` | Fields | Effect |
|---|---|---|
| `terminal_input` | `text`, `submit?=true` | Types into the owning tab's terminal or sends an ACP prompt |
| `open_tab` | `title?`, `agent?`, `command?`, `cwd?` | Opens a new tab (agent preset, shell command, or default shell) |
| `run_command` | `title`, `command`, `cwd?`, `worktree?`, `activate?` | Starts a tracked shell-command task |
| `agent_task` | `title`, `prompt`, `agent?`, `cwd?`, `worktree?`, `base?`, `activate?=true` | Starts a tracked coding-agent task |
| `notify` | `message`, `level?` | Shows a toast + logs to Activity |
| `select_tab` | `tab` | Switches to another tab |
| `permission_respond` | `request_id`, `decision` | Approves (`allow_once`/`allow_always`) or rejects (`reject`) a pending ACP permission request |

A button's `id` is its **action id** (auto-assigned as `act-1`, `act-2`… when omitted). `action_invoke { action_id }` executes the exact same code path as a user click.

### Example: "Run tests" button + "Fix failures" agent task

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
        "description": "cargo test in this terminal",
        "tone": "success",
        "action": { "kind": "terminal_input", "text": "cargo test", "submit": true }
      },
      {
        "label": "Fix failures",
        "action": {
          "kind": "agent_task",
          "title": "Fix failing tests",
          "prompt": "Run cargo test, find the failures and fix them.",
          "agent": "claude",
          "worktree": true
        }
      }
    ]
  }
}
```

Use `ui_update_widget` to update in place (must preserve `kind`; `""` clears `title`/`subtitle`), `ui_remove_widget` to delete, and `ui_clear_panel { keep_system: true }` to clear only custom widgets.

---

## Orchestration

### Structured Task Contracts, DAG Scheduling & Verification Gates

```json
// task_create / task_orchestrate / delegate_task
{
  "title": "Add search API",
  "role": "implementer",
  "prompt": "Implement GET /search with pagination ...",
  "agent": "claude",
  "runtime": "auto",
  "worktree": true,
  "scope": {
    "writable": ["crates/api/**"],
    "readonly": ["crates/core/**"]
  },
  "depends_on": ["Explore API"],
  "verify_cmd": "cargo test -p api",
  "max_verify_retries": 2,
  "permission_policy": "auto_in_worktree",
  "activate": false
}
```

- **Roles (`role`):** `explorer` (default policy: `read_only`), `implementer` (`auto_in_worktree`), `reviewer` (`read_only`), `integrator` (`ask_user`).
- **Scope (`scope`):** `writable` and `readonly` path hints are injected into the task context as prompt guidance for PTY agents and enforced by the ACP permission policy engine for ACP agents.
- **DAG scheduling (`depends_on`):** Tasks with unmet dependencies stay `queued` without spawning a tab/worktree. Once all dependencies reach `done`, Konsol launches the task automatically with a summary of completed dependencies (including branches). If any dependency reaches `failed`/`cancelled`, all transitive blocked dependents (`A → B → C`) are cancelled automatically.
- **Verification gates (`verify_cmd`):** Every completion path (`task_complete`, `task_set_status("done")`, PTY exit 0, and ACP `PromptCompleted` / `Exited`) routes through the same verification gate (`120 s` timeout, `8 KB` output cap). If `verify_cmd` passes, the task becomes `done`; if it fails, Konsol feeds the failure output back to the agent automatically up to `max_verify_retries` (default 2). Cancelled tasks stay locked and cannot be completed or resurrected by late verification signals. You can also trigger verification manually via `task_verify`.
- **Structured completion (`task_complete`):** Workers report `summary`, `files_changed`, `verification`, `risks`, and `followups`. This structured handoff + verification gate status is delivered cleanly to the parent's inbox instead of noisy raw screen scrapes.
- **ACP permission policies (`permission_policy`):** `auto_in_worktree` (auto-allows read-only calls and safe mutations inside the task's worktree/scope, prompts the user in the right sidebar for out-of-scope or destructive operations), `auto_all`, `ask_user`, `read_only`. **Auto mode** (`auto_mode = true`, default, toggleable from Settings → Auto mode) auto-approves ordinary non-`read_only` work, including safe temp cleanup like `rm -rf /tmp/...`, but still **asks** on critical operations: deleting `/`, the home directory or top-level home/system folders, `sudo`, `git ... push` (including `git -C repo push`), production publishes/deploys (`npm/cargo/docker push`, `terraform apply/destroy`, `kubectl delete`), and out-of-scope writes. The approval panel offers **Allow**, **Always Allow** (only for safe in-bounds non-critical requests; persists the scoped `<kind>:<tool>` rule in `always_allow_rules` in `config.toml`), and **Reject**; critical or out-of-bounds requests never persist a coarse rule and always ask again. `permission_policy = read_only` is evaluated first and can never be bypassed by remembered rules; read-only child tasks require an installed ACP adapter on `PATH` and are forced to ACP runtime (no PTY fallback); non-operator agent callers cannot use `tab_create` outside their workspace/worktree or for critical commands. Turn Auto mode off to fall back to policy-driven approvals (manage pending ones via right-panel buttons or `permission_list` / `permission_respond`; agent tasks themselves can never approve permissions).
- **Worktrees & merge:** `worktree: true` runs `git worktree add -b konsol/<slug> <worktree_root>/<repo>/<slug> HEAD` (or `base`), leaving your main checkout untouched. Merge finished branches cleanly with **`worktree_merge`** (`squash`, `target_branch`, `remove_after`).
- **Statuses:** `queued` → `starting` → `working` → `waiting` → `done` / `failed` / `cancelled`.
- **`delegate_task`:** Parent/child lineage tree with `wait: true` (blocks and returns result) or `wait: false` (posts structured result to parent's inbox + queues a wake prompt on the parent).
- **`task_wait`, `task_send` (`auto`/`steer`/`queue`), `task_interrupt` (ACP `session/cancel` or PTY Ctrl+C), `task_cancel { cascade }`, `git_diff`, `worktree_merge`, `worktree_remove`.**

### How agents talk to each other

Konsol forms a **star topology**: every agent connects to the same MCP endpoint, and Konsol is the single source of truth for tasks, messages, and diffs.

1. **Delegation tree:** The lead calls `delegate_task` (or `task_orchestrate`). Children appear indented under their parent in the left Orchestration tree, and their structured results automatically flow back to the parent's inbox + wake queue.
2. **Mailbox:**
   - Worker: `message_send { to: "orchestrator", message: "API done on branch konsol/api" }` (`from` auto-filled from per-task MCP URL)
   - Lead: `message_inbox { unread_only: true, mark_read: true }`
   - Broadcast: `to: "*"` reaches every task; `deliver: true` also types into the recipient's terminal/session.
3. **Follow-ups & steering:** `task_send { task, text, mode: "auto" | "steer" | "queue" }`; `task_interrupt` cancels the active turn or sends Ctrl+C.
4. **Observation:** `konsol_get_state`, `terminal_read`, `terminal_wait`, `task_wait`, and `git_diff`.

See [`examples/orchestrator-prompt.md`](examples/orchestrator-prompt.md) and the `konsol://help` MCP resource for full lead/worker prompt templates.

---

## Configuration

`konsol config show` with defaults:

```toml
default_agent = "opencode"
default_runtime = "auto"                  # auto (ACP when adapter is available, else PTY) | acp | pty
default_permission_policy = "auto_in_worktree"
auto_mode = true                          # Auto mode (default): auto-approve normal work; ask on critical/prod ops; ReadOnly stays read-only
always_allow_rules = []                   # Persistent Always Allow rules (safe in-bounds non-critical requests only; e.g. "edit:shell")
scrollback_lines = 5000
idle_after_ms = 8000
queue_idle_ms = 1500
inject_agent_context = true
auto_wake_parent = true
auto_verify = true
max_verify_retries = 2
persist_state = true
# default_shell = "/bin/zsh"
# worktree_root = "~/.konsol/worktrees"

[mcp]
enabled = true
host = "127.0.0.1"
port = 7777

[ui]
left_width = 26
right_width = 30
default_panels = true
close_shell_on_exit = true      # close user shell tabs automatically on exit
close_task_tabs_on_exit = false # keep task tabs open for inspection
accent = "blue"                 # blue | cyan | green | orange | purple | rose | amber | mono | #RRGGBB

[agents.shell]
command = ""
args = []
startup_delay_ms = 0
runtime = "pty"
mcp_inject = "none"
description = "System shell"

[agents.claude]
command = "claude"
args = []
startup_delay_ms = 1500
runtime = "auto"
acp_command = "claude-agent-acp"
mcp_inject = "claude_config"
description = "Claude Code"

[agents.codex]
command = "codex"
args = []
startup_delay_ms = 1500
runtime = "auto"
acp_command = "codex-acp"
mcp_inject = "codex_flag"
description = "OpenAI Codex CLI"

[agents.opencode]
command = "opencode"
args = []
startup_delay_ms = 1800
runtime = "auto"
acp_command = "opencode"
acp_args = ["acp"]
mcp_inject = "open_code_env"
description = "OpenCode coding agent"

[agents.antigravity]
command = "antigravity"
args = []
startup_delay_ms = 1800
runtime = "auto"
mcp_inject = "antigravity_config"
description = "Google Antigravity agent"
```

You can add custom presets under `[agents.<name>]`. Setting `command = ""` (or `"shell"`) launches your default shell. Optional `ready_pattern` waits for a regex on the PTY screen before sending the initial prompt instead of relying solely on `startup_delay_ms`.

---

## Architecture

```
crates/
  konsol-core/   domain models, UI schema, task contracts (Role/Scope/Permission/Verification), AppCommand + CommandBus (zero I/O)
  konsol-term/   portable-pty + vt100 emulator, TerminalHandle, key->byte encoder
  konsol-acp/    Agent Client Protocol (JSON-RPC 2.0 over stdio) client: initialize, session/new+mcpServers, session/load, prompt, cancel, permissions, scoped fs
  konsol-mcp/    Streamable HTTP MCP server (axum), 42 tools, per-task caller identity, /hooks/event webhook, stdio bridge, konsol://help
  konsol-ui/     pure ratatui renderer: ScreenModel -> draw -> UiHits (sidebars, PTY terminal view, ACP structured transcript & prompt box)
  konsol/        binary: CLI, config, StateStore (persistence), single-owner App, hybrid ACP+PTY orchestration, DAG, verify gates, git worktree + merge
```

- **Single-owner state:** All mutations flow through `App` in the TUI event loop. The MCP server, webhook handler, ACP tasks, and verification workers never mutate state directly; they communicate via `CommandBus` or typed channels.
- **Extensibility:** New widget → `WidgetBody` + `konsol-ui/panel_lines.rs` + `tools.rs`. New action → `ActionSpec` + `App::prepare_action` + `tools.rs`. New MCP tool → `AppCommand` + `commands.rs` + `dispatch.rs` + `tools.rs`.

Detailed architecture guide: [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) · Project report: [`docs/PROJECT-REPORT.md`](docs/PROJECT-REPORT.md)

---

## Testing

```bash
cargo test --workspace                                 # 97 unit & integration tests
cargo clippy --workspace --all-targets -- -D warnings  # 0 warnings
cargo build --release
```

Test coverage includes: widget/action validation, PTY I/O, `OSC 0/2` title sync, `OSC 52` clipboard copy, split `CSI ? 2026` sync frames & `terminal_wait`, end-to-end ACP subprocess handshake (`initialize` / `session/new` with `mcpServers` / `session/prompt` / `session/request_permission`), workspace-scoped fs traversal protection, ACP transcript rendering, text wrapping, left nav (`acp` and `!N` badges), MCP protocol + per-task token authentication & caller ownership + `/hooks/event` webhook, worktree lifecycle + rollback on early launch error + `git_diff` + `worktree_merge` (squash & cleanup), transitive DAG `depends_on` scheduling & failure cancellation, single-gate `verify_cmd` + cancelled-task lock + output capping, ACP permission policy & `permission_respond`, per-recipient broadcast `read_by`, queued messages for unstarted teammates, Plugins overlay & drag-to-select copy on Shell and Orchestration screens, running-agent removal confirmation, right-click rename & legacy task deletion, delegate/parent-wake, steer/queue, cascade cancel, debounced JSONL/atomic `state.json` persistence roundtrip, mouse/keyboard E2E, and CLI/config parsing.

---

## Known Limitations & Roadmap

- Separate daemon / remote client detach-attach is not yet implemented, though task/worktree/message/ACP `session_id` state is persisted to disk and restored on startup.
- ACP `session/load` resume depends on the target agent adapter advertising `agentCapabilities.loadSession`.
- Cross-machine A2A (Agent-to-Agent) delegation is intentionally out of scope; Konsol focuses on fast, local repository/worktree orchestration.
- CLI binary and ACP adapter names (`claude-agent-acp`, `codex-acp`, `opencode acp`, `antigravity`) can be customised in `config.toml` to match your local setup.
