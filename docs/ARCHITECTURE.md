# Konsol Architecture

Konsol is a six-crate Rust workspace. Its goal is to keep the **hybrid ACP + PTY** agent execution plane, the **MCP** tool/UI plane, and the pure **ratatui** rendering layer cleanly separated, while routing every state mutation through a single-owner `App` event loop.

```
                  ┌───────────────────────────────────────┐
   agents ───────▶│ konsol-mcp (axum: /mcp, /hooks/event) │─── CommandBus (mpsc + oneshot) ───┐
   (claude,       │  tools.rs (42) · dispatch.rs · help   │                                   │
    codex,        │  per-task identity (?task=&tab=)      │                                   ▼
    antigravity,  └───────────────────────────────────────┘                       ┌──────────────────────────┐
    opencode)                ▲                                                    │  konsol (binary)         │
   stdio ──▶ konsol mcp-bridge (HTTP/1.1)                                         │  App (single owner)      │
                                                                                  │  commands.rs · store.rs  │
   keys/mouse ───▶ crossterm EventStream ────────────────────────────────────────▶│  DAG · verify · policy   │
                                                                                  │  worktree+merge · loop   │
   screen ◀───── ratatui ◀── konsol-ui::draw(ScreenModel) ◀── render_frame        └──────┬───────────┬───────┘
                                                                                         │           │
   PTY processes ◀── konsol-term (PTY + vt100) ──▶ TerminalEvent ────────────────────────┘           │
   ACP agents    ◀── konsol-acp (JSON-RPC stdio) ──▶ AcpEvent (chunks, tools, perms) ────────────────┘
```

## Crate Responsibilities

| Crate | Dependencies | Responsibilities |
|---|---|---|
| `konsol-core` | serde, tokio-sync, thiserror | Domain types (`Widget`, `ActionSpec`, `ToolbarScope`, `ToolbarButton`, `Project`, `ThemeAccentPreset`, `Orchestration`, `OrchestrationAgent`, `OrchestrationBinding`, `AgentAssignment`, `EffortLevel`, `Task`, `TaskSpec`, `TaskRole`, `TaskScope`, `TaskCompletion`, `VerificationResult`, `PermissionPolicy`, `PermissionRequestRecord`, `TranscriptEntry`, `RuntimeKind`, `AgentMessage`, `WorktreeRecord`), `CallerIdentity`, `AppCommand`, and `CommandBus`. Zero I/O. |
| `konsol-term` | portable-pty, vt100, crossterm | `TerminalHandle`: PTY spawning at exact pane dimensions, `vt100::Callbacks` (`OSC 0/2` title tracking, `OSC 7` CWD change decoding, `OSC 52` clipboard decoding, CSI/OSC capability & color queries), split-safe Synchronized Output (`CSI ? 2026 h/l`) frame coalescing, Unix process-group cleanup, reader/waiter threads, plain-text screen extraction, scrollback, resizing, and key-to-byte encoding (`encode.rs`). |
| `konsol-acp` | tokio, serde_json, konsol-core | `AcpHandle`: ACP v1 JSON-RPC 2.0 over stdio client; `initialize`, `session/new` (`mcpServers` injection), `session/load` resume, `session/prompt`, `session/cancel`, `session/update` streaming, async `session/request_permission` bridging, and workspace-scoped `fs/read_text_file` & `fs/write_text_file`. |
| `konsol-mcp` | axum, tokio, konsol-core, regex | Streamable HTTP MCP endpoint (`/mcp`), provider webhook endpoint (`/hooks/event`), `CallerContext` (`?task=&tab=&token=` / `X-Konsol-*` headers), 42 tool schemas (including `toolbar_get`, `toolbar_upsert_button`, `toolbar_remove_button`), composite tools (`terminal_wait`, `task_wait`, `delegate_task`), `konsol://state` / `konsol://help` resources, and stdio bridge. |
| `konsol-ui` | ratatui, konsol-core, konsol-term | Pure rendering: `ScreenModel` → buffer + `UiHits`. Dynamic `Theme::with_accent` color derivation, dynamic 1–3 line **Action Ribbon** (`render_toolbar`), fixed left navigation (`Shells` + `Projects` recent 4 with 2-space nested orchestrations, `+ New`, `≡ List`), top-right `Plugins` & `Settings` buttons, dedicated **Project Overview**, **Orchestration**, & **Agent Comms** screens, `unicode_width`-aligned vt100 terminal view with drag-selection highlight, **ACP structured transcript + bottom prompt box**, and overlays (`Settings`, `FolderPicker`, `ProjectsList`, `ToolbarEditor`, `Plugins`, `AgentColorPicker`, `ConfirmRemoveAgent`). |
| `konsol` (bin) | all workspace crates | CLI (`config`, `state`, `doctor`, `mcp-url`, `mcp-bridge`), `App`, `clipboard.rs`, `plugins.rs`, Projects/Settings/Action Ribbon controller (`projects.rs`), Orchestration workspace controller (`orchestration.rs`), command executor & per-task token ownership checks (`commands.rs`), automatic PTY MCP + model/effort CLI injection, transitive DAG scheduler, single verification gate, permission policy engine, git worktree + rollback + merge (`worktree.rs`), and universal `~/.konsol/` + debounced JSONL/atomic snapshot persistence (`store.rs`). |

## State & Concurrency Model

1. **Single owner:** `App` lives exclusively on the main event-loop task and mutates via `&mut self`. The MCP server, webhook handler, ACP tasks, and verification workers never mutate `App` directly.
2. **CommandBus:** `(mpsc::Sender<CommandEnvelope>, oneshot::Sender<CommandResult>)`. Both `/mcp` and `/hooks/event` submit `AppCommand`s over this bus.
3. **Driver channels:**
   - `term_rx`: `TerminalEvent::Output` / `TitleChanged` / `ClipboardCopy` / `Exited` (PTY backend).
   - `acp_rx`: `AcpEvent` (`SessionReady`, `MessageChunk`, `ThoughtChunk`, `ToolCall`, `Plan`, `PermissionRequested` + `oneshot`, `PromptCompleted`, `Exited`).
   - `signal_rx`: `AppSignal::SendPrompt` (PTY delayed / ready-pattern prompt delivery), `PromptGateDetected` / `PromptTimedOut`, `ModelsDiscovered`, `PluginInstallFinished`, and `VerificationFinished` (async `verify_cmd` result).
4. **Event loop (`main.rs`, biased `tokio::select!`):** `signal_rx` → `acp_rx` → `cmd_rx` → `term_rx` → `EventStream` (keyboard/mouse/paste) → 250 ms `tick` → `SIGINT`. After processing events, `app.drain_pending().await` runs deferred UI actions and launches newly unblocked DAG tasks (`ready_queued_tasks`) immediately.

## Hybrid ACP + PTY Execution Model

- **Runtime selection (`RuntimeKind`):**
  - `auto` (default): For prompt tasks, selects **ACP** when the agent preset's `acp_command` is available on `PATH`, otherwise falls back to **PTY**. Interactive tabs (`tab_create`, `+`) default to PTY unless `acp` is explicitly requested.
  - `acp`: Forces ACP; returns a clear error if no `acp_command` is configured.
  - `pty`: Forces PTY.
- **ACP lifecycle (`konsol-acp`):**
  1. Spawns the adapter (`opencode acp`, `claude-agent-acp`, `codex-acp`, etc.) with piped `stdin`/`stdout`/`stderr`.
  2. Executes `initialize` → `session/new` (or `session/load` when resuming a previous `acp_session_id`), passing `cwd` and Konsol's per-task HTTP MCP server (`http://127.0.0.1:<port>/mcp?task=<id>&tab=<tab_id>` + `X-Konsol-Task-Id` header) inside `mcpServers`.
  3. `send_prompt` awaits handshake readiness (`ready_notify`) automatically and invokes `session/prompt` — zero `startup_delay_ms` heuristics.
  4. Incoming `session/request_permission` requests are handled asynchronously in a spawned task so stdout reading never blocks while waiting for user approval.
- **PTY automatic MCP injection (`McpInjectMode`):**
  - `write_claude_mcp`: Writes a private (0600) file in the tab's link directory and appends `--mcp-config <path>`.
  - `codex_flag`: Appends `-c mcp_servers.konsol.url="<url>"` and a matching `tool_timeout_sec`.
  - `open_code_env`: Sets `OPENCODE_CONFIG_CONTENT` JSON.
  - `antigravity_config`: Adds a per-tab folder with `.agents/mcp_config.json` and `hooks.json` (`--add-dir`, `--no-server`). Versions without these flags fall back to one shared entry: it safely upserts `mcpServers.konsol.url` into `~/.gemini/config/mcp_config.json` (preserving all existing user MCP servers).
  - Every tab also receives per-session `KONSOL_MCP_URL` and `KONSOL_HOOK_URL`.
- **Agent link (`agent_link.rs`):** status hooks, session resume, Auto mode flags and MCP time limits per CLI. Files live in `<state_dir>/agent-links/<pid>-<tab_id>/` (0600, they hold the task token) and are removed with the tab. Once an agent has reported a turn start, silence counts as waiting only after two minutes instead of `idle_after_ms`.
  - When `ready_pattern` is configured on a PTY preset, prompt delivery watches the terminal screen for a regex match instead of sleeping blindly.

## Structured Orchestration Flow

1. **Task contract (`TaskSpec`):** `role`, `scope` (`writable`/`readonly`), `depends_on`, `verify_cmd`, `max_verify_retries`, `permission_policy`, `runtime`, `worktree`, `parent`.
2. **DAG scheduler (`depends_on`):**
   - If any dependency is not yet `done`, the task is stored as `TaskStatus::Queued` with `pending_spec` (no tab or worktree created yet).
   - Whenever any task reaches a terminal status, `schedule_dependents()` loops to a fixed point: all transitive tasks with a `failed`/`cancelled` dependency (`A → B → C`) are automatically marked `Cancelled`; tasks whose dependencies are all `done` are enqueued onto `ready_queued_tasks` and started with a summary of completed dependencies.
3. **Verification gate (`verify_cmd`):**
   - Single gate enforced across `task_complete`, `task_set_status("done")`, PTY exit 0, and ACP `PromptCompleted` / `Exited` when `auto_verify = true` (`120 s` timeout, `8 KB` output cap, `task.verifying` guard). Cancelled tasks stay locked and ignore late `VerificationFinished` signals.
   - On pass → marks task `Done` and delivers structured completion + verification summary to the parent.
   - On failure with `attempts <= max_verify_retries` → feeds failure output back into the live agent (`Working`). Once retries are exhausted → marks task `Failed`.
4. **Permission policy engine (`PermissionPolicy`):**
   - `auto_all`: Automatically allows all requests.
   - `read_only`: Allows read-only operations (`read`/`search`/`fetch`/`think`) and rejects mutations.
   - `auto_in_worktree`: Allows read-only operations and non-destructive mutations inside the task's worktree + `scope.writable`; prompts the user for out-of-bounds paths or destructive commands (`git push`, `sudo`, `rm -rf /`).
   - `ask_user`: Routes every request to the right-sidebar **Approvals** widget and `permission_list` / `permission_respond` (`allow_always` is remembered per task).
5. **Structured parent reporting:** `notify_parent_if_needed` prefers `TaskCompletion` + `VerificationResult` summaries over raw terminal tails, posts to the parent's inbox, and queues a wake prompt when the parent is alive.
6. **Git merge (`worktree_merge`):** Ensures clean working trees, builds the `--no-ff` or `--squash` merge in a temporary worktree off the event loop, runs the task's `verify_cmd` on it, then fast-forwards the target branch (which stays untouched on conflict or failure), and optionally cleans up the worktree and branch (`remove_after: true`).
7. **Persistence (`StateStore`):** Saves universal Orchestration definitions atomically as individual JSON files under `~/.konsol/orchestrations/<id>.json` (`$KONSOL_HOME/orchestrations`) with each orchestration's canonical workspace `cwd`, so launching Konsol from any directory restores all orchestrations and reconciles member `task_id`/`tab_id` links (`reconcile_orchestrations`). Runtime task/message/worktree mutations debounce writes to `<state_dir>/state.json` (via `save_snapshot_only`, avoiding duplicate orchestration disk rewrites) and flush on tick and shutdown alongside append-only `<state_dir>/events.jsonl`.

## Agent Features

- `features.rs`: the on/off switches of `[features]`, shown in Settings.
- `extras.rs`: what the lists and forms do; `palette.rs` (app and UI crate) holds the shared list and form dialogs.
- Slow work (Git, `gh`, reading conversations) runs in a background task and comes back to the event loop as `AppSignal::Then`.
- `checkpoints.rs`: snapshots through a private Git index and refs. Claude Code's `UserPromptSubmit` hook is answered only after the snapshot (at most 4 s), so no edit precedes it.
- `attention.rs`, `desktop_notify.rs`, `awake.rs`: waiting marks, notifications and the sleep inhibitor.
- `worktree_setup.rs`: `.env*` copies and the approved setup command, run in the agent's own terminal before the agent.
- `schedules.rs`: `~/.konsol/schedules.json`; a run is claimed under a lock file before it starts, so two instances do not start it twice.
- Profiles: `AgentConfig.base` names the built-in agent whose options, hooks and usage reader apply.

## Testing Strategy

- `konsol-core` (8): widget/action validation, role/policy/runtime parsing, slug/id helpers.
- `konsol-term` (11): real `/bin/sh` PTY I/O, Ctrl+C, resize, `OSC 0/2` title sync, `OSC 7` CWD change decoding, split `CSI ? 2026` sync frames, `OSC 52` clipboard decoding, key encoding.
- `konsol-acp` (2): scoped fs path-traversal protection + real Python mock ACP subprocess verifying `initialize` → `session/new` (`mcpServers`) → `session/prompt` → `session/update` → `session/request_permission`.
- `konsol-mcp` (15): MCP protocol, 42 tool schemas, `/mcp?task=...&token=...` caller identity, `/hooks/event` webhook, error codes, stdio bridge.
- `konsol-ui` (14): wrapping, widgets, left navigation `Projects` + nested orchestrations (`acp`/`!N` badges), `unicode_width` block-logo & wide-glyph terminal rendering, and `TestBackend` rendering of ACP transcripts + prompt input.
- `konsol` (47): Settings dialog (`Cmd+Shift+P`, accent presets + custom `#RRGGBB`, Plugins jump), dynamic 1–3 line customizable Action Ribbon (`toolbar_get`/`toolbar_upsert_button`/`toolbar_remove_button` + TUI art click), `Projects` sidebar (recent 4 + 2-space nested orchestrations, macOS-safe Folder Picker, `≡ List`, Project Overview), per-agent color picker & brand defaults, dedicated Orchestration & **Agent Comms** workspace UI, **Plugins** ACP adapter dialog & drag-to-select clipboard copy, per-task token auth & ownership checks, Antigravity `mcp_config.json` upsert, interactive trust/setup prompt guard, universal `~/.konsol/` persistence, worktree + `worktree_merge`, transitive DAG `depends_on`, single `verify_cmd` gate, real ACP task + permission policy, `/hooks/event`, Quit confirmation dialog & process-group shutdown, mouse/keyboard E2E, config/CLI.

## Terminals that outlive Konsol

`konsol keep-terminal` (hidden) is the keeper of one terminal: it owns the PTY and talks to Konsol over a private Unix socket in `<state dir>/terminals/`. It remembers the last 1 MB of output and the screen before that, so the next Konsol can rebuild the tab. The name of the socket is `<pid of the first Konsol>-<tab id>`, the same as that of the tab's directory in `agent-links/`. The metadata (task, token, MCP address) only lives in the memory of the keeper. If a keeper cannot be started, Konsol opens the PTY itself.

At startup `App::restore_tabs` first takes over running terminals (`kept.rs`), then opens the rest again. Nothing is taken over while another Konsol runs.
