# Konsol Architecture

Konsol is a six-crate Rust workspace. Its goal is to keep the **hybrid ACP + PTY** agent execution plane, the **MCP** tool/UI plane, and the pure **ratatui** rendering layer cleanly separated, while routing every state mutation through a single-owner `App` event loop.

```
                  ┌───────────────────────────────────────┐
   agents ───────▶│ konsol-mcp (axum: /mcp, /hooks/event) │─── CommandBus (mpsc + oneshot) ───┐
   (claude,       │  tools.rs (39) · dispatch.rs · help   │                                   │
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
| `konsol-core` | serde, tokio-sync, thiserror | Domain types (`Widget`, `ActionSpec`, `Orchestration`, `OrchestrationAgent`, `AgentAssignment`, `EffortLevel`, `Task`, `TaskSpec`, `TaskRole`, `TaskScope`, `TaskCompletion`, `VerificationResult`, `PermissionPolicy`, `PermissionRequestRecord`, `TranscriptEntry`, `RuntimeKind`, `AgentMessage`, `WorktreeRecord`), `AppCommand`, and `CommandBus`. Zero I/O. |
| `konsol-term` | portable-pty, vt100, crossterm | `TerminalHandle`: PTY spawning at exact pane dimensions, Synchronized Output (`CSI ? 2026 h/l`) frame coalescing, Unix process-group cleanup, reader/waiter threads, plain-text screen extraction, scrollback, resizing, and key-to-byte encoding (`encode.rs`). |
| `konsol-acp` | tokio, serde_json, konsol-core | `AcpHandle`: ACP v1 JSON-RPC 2.0 over stdio client; `initialize`, `session/new` (`mcpServers` injection), `session/load`, `session/prompt`, `session/cancel`, `session/update` streaming, async `session/request_permission` bridging, and workspace-scoped `fs/read_text_file` & `fs/write_text_file`. |
| `konsol-mcp` | axum, tokio, konsol-core, regex | Streamable HTTP MCP endpoint (`/mcp`), provider webhook endpoint (`/hooks/event`), `CallerContext` (`?task=&tab=` / `X-Konsol-*` headers), 39 tool schemas, composite tools (`terminal_wait`, `task_wait`, `delegate_task`), `konsol://state` / `konsol://help` resources, and stdio bridge. |
| `konsol-ui` | ratatui, konsol-core, konsol-term | Pure rendering: `ScreenModel` → buffer + `UiHits`. Width-aware text wrapping, fixed left navigation (`Shells` + `Orchestration` workspaces & task tree), dedicated **Orchestration workspace screen** (live stats + clickable `Task & Role`, `Model`, `Effort`, `Worktree` chips), `unicode_width`-aligned vt100 terminal view, **ACP structured transcript + bottom prompt box**, and overlays. |
| `konsol` (bin) | all workspace crates | CLI (`config`, `state`, `doctor`, `mcp-url`, `mcp-bridge`), `App`, Orchestration workspace controller (`orchestration.rs`), command executor (`commands.rs`), automatic PTY MCP + model/effort CLI injection, DAG scheduler, verification gate, permission policy engine, git worktree + merge (`worktree.rs`), and JSONL + atomic snapshot persistence (`store.rs`). |

## State & Concurrency Model

1. **Single owner:** `App` lives exclusively on the main event-loop task and mutates via `&mut self`. The MCP server, webhook handler, ACP tasks, and verification workers never mutate `App` directly.
2. **CommandBus:** `(mpsc::Sender<CommandEnvelope>, oneshot::Sender<CommandResult>)`. Both `/mcp` and `/hooks/event` submit `AppCommand`s over this bus.
3. **Driver channels:**
   - `term_rx`: `TerminalEvent::Output` / `Exited` (PTY backend).
   - `acp_rx`: `AcpEvent` (`SessionReady`, `MessageChunk`, `ThoughtChunk`, `ToolCall`, `Plan`, `PermissionRequested` + `oneshot`, `PromptCompleted`, `Exited`).
   - `signal_rx`: `AppSignal::SendPrompt` (PTY delayed / ready-pattern prompt delivery) and `AppSignal::VerificationFinished` (async `verify_cmd` result).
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
  - `claude_config`: Writes `<state_dir>/mcp-configs/<tab_id>.json` and appends `--mcp-config <path>`.
  - `codex_flag`: Appends `-c mcp_servers.konsol.url="<url>"`.
  - `open_code_env`: Sets `OPENCODE_CONFIG_CONTENT` JSON.
  - `antigravity_config`: Safely upserts `mcpServers.konsol.url` into `~/.gemini/config/mcp_config.json` (preserving all existing user MCP servers).
  - Every tab also receives per-session `KONSOL_MCP_URL` and `KONSOL_HOOK_URL`.
  - When `ready_pattern` is configured on a PTY preset, prompt delivery watches the terminal screen for a regex match instead of sleeping blindly.

## Structured Orchestration Flow

1. **Task contract (`TaskSpec`):** `role`, `scope` (`writable`/`readonly`), `depends_on`, `verify_cmd`, `max_verify_retries`, `permission_policy`, `runtime`, `worktree`, `parent`.
2. **DAG scheduler (`depends_on`):**
   - If any dependency is not yet `done`, the task is stored as `TaskStatus::Queued` with `pending_spec` (no tab or worktree created yet).
   - Whenever any task reaches a terminal status, `schedule_dependents()` runs: tasks with a `failed`/`cancelled` dependency are automatically marked `Cancelled`; tasks whose dependencies are all `done` are enqueued onto `ready_queued_tasks` and started with a summary of completed dependencies.
3. **Verification gate (`verify_cmd`):**
   - Triggered on `task_complete` or ACP `PromptCompleted` (`end_turn`) when `auto_verify = true`.
   - On pass → marks task `Done` and delivers structured completion + verification summary to the parent.
   - On failure with `attempts <= max_verify_retries` → feeds failure output back into the live agent (`Working`). Once retries are exhausted → marks task `Failed`.
4. **Permission policy engine (`PermissionPolicy`):**
   - `auto_all`: Automatically allows all requests.
   - `read_only`: Allows read-only operations (`read`/`search`/`fetch`/`think`) and rejects mutations.
   - `auto_in_worktree`: Allows read-only operations and non-destructive mutations inside the task's worktree + `scope.writable`; prompts the user for out-of-bounds paths or destructive commands (`git push`, `sudo`, `rm -rf /`).
   - `ask_user`: Routes every request to the right-sidebar **Approvals** widget and `permission_list` / `permission_respond` (`allow_always` is remembered per task).
5. **Structured parent reporting:** `notify_parent_if_needed` prefers `TaskCompletion` + `VerificationResult` summaries over raw terminal tails, posts to the parent's inbox, and queues a wake prompt when the parent is alive.
6. **Git merge (`worktree_merge`):** Ensures clean working trees, performs `--no-ff` or `--squash` merges, aborts cleanly on conflicts (`merge --abort` / `reset --hard HEAD`), and optionally cleans up the worktree and branch (`remove_after: true`).
7. **Persistence (`StateStore`):** Saves universal Orchestration definitions atomically as individual JSON files under `~/.konsol/orchestrations/<id>.json` (`$KONSOL_HOME/orchestrations`) with each orchestration's canonical workspace `cwd`, so launching Konsol from any directory restores all orchestrations and resumes their agents/shells in their original workspace. Also writes `<state_dir>/state.json` atomically (`tmp` + rename) and appends events to `<state_dir>/events.jsonl` for tasks, worktrees, messages, activity, permission history, and ACP `session_id`s.

## Testing Strategy

- `konsol-core` (8): widget/action validation, role/policy/runtime parsing, slug/id helpers.
- `konsol-term` (7): real `/bin/sh` PTY I/O, Ctrl+C, resize, key encoding.
- `konsol-acp` (2): scoped fs path-traversal protection + real Python mock ACP subprocess verifying `initialize` → `session/new` (`mcpServers`) → `session/prompt` → `session/update` → `session/request_permission`.
- `konsol-mcp` (15): MCP protocol, 39 tool schemas, `/mcp?task=...` caller identity, `/hooks/event` webhook, error codes, stdio bridge.
- `konsol-ui` (14): wrapping, widgets, left navigation tree (`acp`/`!N` badges), `unicode_width` block-logo & wide-glyph terminal rendering, and `TestBackend` rendering of ACP transcripts + prompt input.
- `konsol` (34): dedicated Orchestration workspace UI (stats, `+ Add Agent`, `Task & Role` presets incl. optional `Lead / Manager` + custom instructions, 2D keyboard & mouse navigation, live searchable `Model` discovery for OpenCode/Codex/Antigravity/Claude + `Effort` + `PTY/ACP` toggle, Antigravity `mcp_config.json` upsert, **Agent Comms UI** tab & live composer + smart teammate routing, interactive trust/setup prompt guard, universal `~/.konsol/orchestrations/` cross-directory workspace resume), widget lifecycle, PTY/tab commands, mailbox, worktree + `git_diff` + `worktree_merge` (squash + cleanup), DAG `depends_on`, `task_complete` + `verify_cmd`, real ACP task + permission policy + `permission_respond`, `/hooks/event`, `StateStore` persistence roundtrip, delegate/wake, steer/queue, cascade cancel, Quit confirmation dialog & process-group shutdown, mouse/keyboard E2E, config/CLI.
