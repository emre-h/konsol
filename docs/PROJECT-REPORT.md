# Konsol — Project Report

> Hybrid ACP + PTY + MCP-customisable terminal workspace and coding-agent orchestrator
> Version: **0.1.0** · Workspace: `konsol` · Rust (edition 2024, `rustc 1.98`) · 6 crates · ~19,600 lines

---

## 1. Overview

**Konsol** is a Rust TUI where each tab displays either a real PTY or a structured **ACP (Agent Client Protocol)** session transcript in the centre, flanked by **left and right sidebars shaped live by agents over MCP**.

The architecture rests on four core principles:

1. **Hybrid Dual-Plane Execution (ACP + PTY):** ACP-capable coding agents (`opencode acp`, `claude-agent-acp`, `codex-acp`) are driven deterministically over JSON-RPC stdio (`konsol-acp`), while interactive CLI TUIs and plain user shells run in a full `vt100` PTY (`konsol-term`).
2. **MCP-Native Tool & UI Plane:** Konsol embeds a Streamable HTTP MCP server (39 tools + `/hooks/event` webhook endpoint). Every task connects with per-task caller identity (`/mcp?task=<id>&tab=<id>`), injected automatically via ACP `mcpServers` or PTY CLI flags/env (`--mcp-config`, `-c`, `OPENCODE_CONFIG_CONTENT`).
3. **Structured Orchestration & Safety:** Tasks carry explicit contracts — role (`explorer`/`implementer`/`reviewer`/`integrator`), path `scope`, DAG `depends_on`, `verify_cmd` verification gate with automatic retries, and ACP `permission_policy` (`auto_in_worktree`/`auto_all`/`ask_user`/`read_only`).
4. **Durability & Integration:** Single-owner `App` state, isolated git worktree + `worktree_merge` lifecycle, and atomic `state.json` + append-only `events.jsonl` persistence.

### Feature Summary

| Area | Capabilities |
|---|---|
| **Interface** | Clickable TUI; top tab bar with `×`, left `Shells` + `Orchestration` rooms & task tree (`acp`/`!N`/`⇥N` badges), dedicated **Orchestration workspace screen** (live stats, `[ + Add Agent ]`, inline `Task & Role` preset/custom picker, `Model` & `Effort` pickers), `unicode_width`-aligned PTY + Synchronized Output (`CSI ? 2026 h/l`) or **ACP structured transcript + prompt box**, right MCP widgets & clickable **Approvals** buttons, `Ctrl+Esc`/`Ctrl+Q` Quit confirmation dialog |
| **ACP Engine (`konsol-acp`)** | JSON-RPC 2.0 over stdio client: `initialize`, `session/new` (`mcpServers` injection), `session/load`, `session/prompt`, `session/cancel`, `session/update`, `session/request_permission`, workspace-scoped `fs/read_text_file` & `fs/write_text_file` |
| **MCP & Webhooks (`konsol-mcp`)** | Streamable HTTP (`/mcp`), **39 tools**, per-task identity (`?task=&tab=`, `X-Konsol-*`), `POST /hooks/event` provider webhook, `konsol://state` + `konsol://help`, stdio bridge |
| **Auto MCP Injection** | ACP `mcpServers`; PTY Claude (`--mcp-config`), Codex (`-c mcp_servers.konsol.url=...`), OpenCode (`OPENCODE_CONFIG_CONTENT`), Antigravity (`~/.gemini/config/mcp_config.json` upsert) + interactive trust/setup guard |
| **Structured Orchestration** | `task_create` / `task_orchestrate` / `delegate_task`, roles, file scope, DAG `depends_on`, `task_complete`, `task_verify` + automatic retry verification gate |
| **Permission Policies** | `auto_in_worktree`, `auto_all`, `ask_user`, `read_only`; right-panel `[✓ Allow]` / `[✗ Reject]` buttons + `permission_list` / `permission_respond` |
| **Git Lifecycle** | Isolated worktrees (`konsol/<slug>`), `git_diff`, **`worktree_merge`** (regular/squash + clean conflict abort + `remove_after`), `worktree_remove` |
| **Persistence (`store.rs`)** | Universal `~/.konsol/orchestrations/<id>.json` (preserves canonical workspace `cwd`, roles, models & effort across any launch directory) + atomic `state.json` & append-only `events.jsonl`, `konsol state [path|show|clear]` |
| **Quality** | **81 tests passing**, `clippy --all-targets -- -D warnings` clean (0 warnings), clean process-group shutdown, release build verified |

---

## 2. Workspace & Crate Map

```
crates/
├── konsol-core/ (~1,650 LOC ·  8 tests)  Domain model, task contracts, permissions, AppCommand, CommandBus
├── konsol-term/ (~830 LOC   ·  7 tests)  portable-pty + vt100 emulator, key->byte encoder
├── konsol-acp/  (~1,240 LOC ·  2 tests)  ACP v1 JSON-RPC stdio client, mcpServers, permissions, scoped fs
├── konsol-mcp/  (~3,410 LOC · 15 tests)  Streamable HTTP MCP (39 tools), ?task= identity, /hooks/event, stdio bridge
├── konsol-ui/   (~3,500 LOC · 14 tests)  Pure ratatui rendering: panels, nav tree, Orchestration workspace UI, PTY and ACP transcript/input
└── konsol/      (~12,800 LOC · 35 tests) CLI, config, models, App, Orchestration & Comms controller, DAG, verify gate, policy engine, worktree+merge, StateStore
```

Total: **6 crates**, **~24,300 lines of Rust**, **39 MCP tools**, **81 automated tests**.

---

## 3. MCP Tools (39) & Webhook Endpoint

| Group | Tools |
|---|---|
| State (7) | `konsol_get_state`, `tab_list`, `task_list`, `task_get`, `task_wait`, `worktree_list`, `git_diff` |
| UI (7) | `ui_add_widget`, `ui_update_widget`, `ui_remove_widget`, `ui_clear_panel`, `ui_set_panel_title`, `action_invoke`, `notify` |
| Tabs & Terminals (9) | `tab_create`, `tab_select`, `tab_rename`, `tab_close`, `terminal_send`, `terminal_key`, `terminal_read`, `terminal_wait`, `terminal_interrupt` |
| Orchestration (9) | `task_create`, `task_orchestrate`, `delegate_task`, **`task_complete`**, **`task_verify`**, `task_send` (`auto`/`steer`/`queue`), `task_interrupt`, `task_cancel` (`cascade`), `task_set_status` |
| ACP Permissions (2) | **`permission_list`**, **`permission_respond`** |
| Messaging (2) | `message_send`, `message_inbox` |
| Git (3) | `worktree_create`, **`worktree_merge`**, `worktree_remove` |

- **Per-task identity:** `/mcp?task=<id>&tab=<id>` or `X-Konsol-Task-Id` / `X-Konsol-Tab-Id` headers automatically populate `task`, `from`, `parent`, and `tab`.
- **Provider webhook:** `POST /hooks/event?task=<id>` accepts JSON payloads from Claude Code (`Stop`, `Notification`, `PermissionRequest`, `PreToolUse`) or custom scripts to update task status immediately without idle-timeout heuristics.

---

## 4. End-to-End Orchestration Flow

1. **Plan & Contract:** The lead submits tasks via `task_orchestrate` or `delegate_task` with `role`, `scope`, `depends_on`, `verify_cmd`, `permission_policy`, and `runtime` (`auto`/`acp`/`pty`).
2. **DAG Scheduling:** Tasks with unmet `depends_on` remain `queued`; once upstream tasks reach `done`, Konsol launches them automatically with completed dependency summaries. Failed/cancelled dependencies cascade cancellation to blocked dependents.
3. **Execution & Permissions:** ACP workers connect automatically to Konsol's MCP server via `session/new`, receive prompts via `session/prompt`, and route permissions through Konsol's policy engine (surfacing user prompts in the right-panel **Approvals** widget).
4. **Verification Gate & Handoff:** On `task_complete` (or ACP `end_turn`), Konsol runs `verify_cmd`. Failures are fed back automatically up to `max_verify_retries`; passing tasks transition to `done` and deliver a structured completion + verification report to the parent.
5. **Merge & Cleanup:** The lead inspects diffs with `git_diff` and merges cleanly via `worktree_merge { task, squash, remove_after }`.

---

## 5. CLI, Config & Persistence

```bash
konsol                              # TUI (current directory)
konsol -C ~/proj                    # set working directory
konsol -- claude                    # open initial tab directly with a command
konsol --mcp-port 7800              # override MCP port
konsol --no-mcp                     # run without MCP server
konsol mcp-url                      # print running instance MCP URL
konsol mcp-bridge                   # stdio <-> HTTP MCP bridge
konsol config [path|show|init]      # configuration management
konsol state [path|show|clear]      # inspect or clear persisted state.json / events.jsonl
konsol doctor                       # environment, git, ACP adapter, and MCP diagnostics
```

State directory (`~/.local/state/konsol/` or `$KONSOL_STATE_DIR`):
- `instance.json`: live instance discovery metadata
- `state.json`: atomic snapshot of tasks, worktrees, messages, permissions, and ACP `session_id`s
- `events.jsonl`: append-only JSONL event log
- `mcp-configs/`: auto-generated per-tab `--mcp-config` files for Claude Code PTY sessions
- `konsol.log`: tracing logs

---

## 6. Verification & Test Suite

```bash
cargo clippy --workspace --all-targets -- -D warnings   # 0 warnings
cargo test --workspace                                   # 81 / 81 passed
cargo build --release                                    # release binary verified
```

| Crate | Tests | Key Coverage |
|---|---|---|
| `konsol-core` | 8 | Widget/action validation, role/policy/runtime parsing, slug/id utilities |
| `konsol-term` | 7 | Real `/bin/sh` PTY output, Ctrl+C, resize, key encoding |
| `konsol-acp` | 2 | Path traversal protection + real Python mock ACP subprocess (`initialize`, `session/new` with `mcpServers`, `session/prompt`, `session/request_permission`) |
| `konsol-mcp` | 15 | MCP protocol, 39 tool schemas, `/mcp?task=...` caller identity, `/hooks/event`, stdio bridge |
| `konsol-ui` | 14 | Wrapping, widgets, left nav tree (`acp`/`!N` badges), Unicode block-logo & wide-glyph terminal rendering, ACP transcript + prompt input rendering |
| `konsol` | 35 | Dedicated Orchestration workspace UI, safe Delete confirmation dialog (preserves workspace files), & **Agent Comms UI** (card-framed timeline, team pills, All/Direct/Broadcast filters, framed composer, smart teammate routing), stats, `+ Add Agent`, `Task & Role` presets incl. optional `Lead / Manager` + custom instructions, 2D keyboard/mouse nav, dynamic live `Model` discovery & filtering for OpenCode/Codex/Antigravity/Claude + `Effort` + `PTY/ACP` toggle, Antigravity `mcp_config.json` upsert, interactive trust-gate prompt guard, universal `~/.konsol/orchestrations/` cross-directory resume, worktree + `git_diff` + `worktree_merge` (squash), DAG `depends_on`, `task_complete` + `verify_cmd`, ACP permission policy & `permission_respond`, `/hooks/event`, `StateStore` persistence, delegate/wake, steer/queue, cascade cancel, Quit confirmation dialog & child process-group shutdown, mouse/keyboard E2E |

---

*Snapshot as of December 19, 2026: 6 crates, ~24,300 lines of Rust, 39 MCP tools + `/hooks/event`, hybrid ACP v1 + PTY orchestration, live model discovery, Agent Comms UI, universal `~/.konsol/orchestrations/` workspace, 81 tests passing, zero clippy warnings, release binary ready.*
