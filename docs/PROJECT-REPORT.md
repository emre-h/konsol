# Konsol — Project Report

> Hybrid ACP + PTY + MCP-customisable terminal workspace and coding-agent orchestrator
> Version: **0.1.0** · Workspace: `konsol` · Rust (edition 2024, `rustc 1.98`) · 6 crates · ~34,500 lines

---

## 1. Overview

**Konsol** is a Rust TUI where each tab displays either a real PTY or a structured **ACP (Agent Client Protocol)** session transcript in the centre, flanked by **left and right sidebars shaped live by agents over MCP**.

The architecture rests on four core principles:

1. **Hybrid Dual-Plane Execution (ACP + PTY):** ACP-capable coding agents (`opencode acp`, `claude-agent-acp`, `codex-acp`) are driven deterministically over JSON-RPC stdio (`konsol-acp`), while interactive CLI TUIs and plain user shells run in a full `vt100` PTY (`konsol-term`).
2. **MCP-Native Tool & UI Plane:** Konsol embeds a Streamable HTTP MCP server (42 tools + `/hooks/event` webhook endpoint). Every task connects with per-task caller identity and an unguessable per-task token (`/mcp?task=<id>&tab=<id>&token=<tok>` / `X-Konsol-Token`), injected automatically via ACP `mcpServers` or PTY CLI flags/env (`--mcp-config`, `-c`, `OPENCODE_CONFIG_CONTENT`, Antigravity `mcp_config.json` upsert), enforcing caller ownership across task mutations and preventing message sender spoofing. Agents can customize both sidebars (`ui_*`) and the dynamic 1–3 line **Action Ribbon** (`toolbar_get`, `toolbar_upsert_button`, `toolbar_remove_button`) across Global and Project scopes.
3. **Structured Orchestration & Safety:** Tasks carry explicit contracts — role (`explorer`/`implementer`/`reviewer`/`integrator`), path `scope` (prompt guidance in PTY; enforced in ACP), transitive DAG `depends_on`, a single non-bypassable `verify_cmd` verification gate (`120 s` timeout, `8 KB` output cap, automatic retries, cancelled-task lock), and ACP `permission_policy` (`auto_in_worktree`/`auto_all`/`ask_user`/`read_only`).
4. **Durability & Integration:** Single-owner `App` state, isolated git worktree + early-error rollback + `worktree_merge` lifecycle, universal `~/.konsol/orchestrations/<id>.json` workspaces, and debounced atomic `state.json` + append-only `events.jsonl` persistence.

### Feature Summary

| Area | Capabilities |
|---|---|
| **Interface** | Clickable TUI; top tab bar with `×`, top-right **`Plugins N/M`** ACP adapter installer (`Ctrl+B P`), and **`Settings`** (`Cmd+Shift+P` / `Ctrl+Shift+P` / `Ctrl+B ,` — live Theme Accent presets + custom `#RRGGBB`, MCP & Hooks server enable/port with live graceful restart, version info, ACP Plugins link); dynamic 1–3 line **Action Ribbon** (Global & per-Project custom buttons with 2-line TUI art icons); left `Shells` (dynamic `OSC 7` folder / `OSC 0/2` session titles) + **`Projects`** (recent 4 projects with orchestrations indented 2 spaces, macOS-safe `+ New` Folder Picker with `Go`/`Choose`/`+ New Folder`, `≡ List` searchable browser, and dedicated **Project Overview** screen); dedicated **Orchestration workspace screen** (live stats, `[ + Add Agent ]`, per-agent color picker & brand defaults, `Task & Role` preset/custom picker, live `Model` & `Effort` pickers, **Agent Comms** tab); `unicode_width`-aligned PTY + `OSC 52` clipboard + drag-to-select copy, **ACP structured transcript + prompt box**, on-demand right MCP widgets & **Approvals** buttons, `Ctrl+Esc`/`Ctrl+Q` Quit dialog |
| **ACP Engine (`konsol-acp`)** | JSON-RPC 2.0 over stdio client: `initialize`, `session/new` (`mcpServers` injection), `session/load` resume on agent restart, `session/prompt`, `session/cancel`, `session/update`, `session/request_permission`, workspace-scoped `fs/read_text_file` & `fs/write_text_file` |
| **MCP & Webhooks (`konsol-mcp`)** | Streamable HTTP (`/mcp`), **42 tools** (incl. `toolbar_get`, `toolbar_upsert_button`, `toolbar_remove_button`), per-task token-authenticated identity (`?task=&tab=&token=`, `X-Konsol-*`), `POST /hooks/event` provider webhook, `konsol://state` + `konsol://help`, stdio bridge |
| **Auto MCP Injection** | ACP `mcpServers`; PTY Claude (`--mcp-config`), Codex (`-c mcp_servers.konsol.url=...`), OpenCode (`OPENCODE_CONFIG_CONTENT`), Antigravity (`~/.gemini/config/mcp_config.json` upsert) + interactive trust/setup guard with timeout notification |
| **Structured Orchestration** | `task_create` / `task_orchestrate` / `delegate_task`, roles, file scope, transitive DAG `depends_on`, `task_complete`, `task_verify` + single non-bypassable verification gate (`120 s` timeout, `8 KB` cap, cancelled-task lock), running-agent removal confirmation |
| **Permission Policies** | `auto_in_worktree`, `auto_all`, `ask_user`, `read_only`; right-panel `[✓ Allow]` / `[✗ Reject]` buttons + `permission_list` / `permission_respond` |
| **Git Lifecycle** | Isolated worktrees (`konsol/<slug>`) with automatic rollback on early launch error, `git_diff`, **`worktree_merge`** (regular/squash + clean conflict abort + `remove_after`), `worktree_remove` |
| **Persistence (`store.rs`)** | Universal `~/.konsol/projects/<id>.json`, `~/.konsol/toolbar.json`, and `~/.konsol/orchestrations/<id>.json` (preserving projects, global/project Action Ribbon buttons, canonical workspace `cwd`, roles, colors, models & effort across any launch directory) + `config.toml` `[ui].accent` + debounced atomic `state.json` & append-only `events.jsonl`, `konsol state [path|show|clear]` |
| **Quality** | **97 tests passing**, `clippy --all-targets -- -D warnings` clean (0 warnings), clean process-group shutdown, release build verified |

---

## 2. Workspace & Crate Map

```
crates/
├── konsol-core/ (~2,200 LOC ·  8 tests)  Domain model, Project/Toolbar/ThemeAccent, task contracts, permissions, CallerIdentity, AppCommand, CommandBus
├── konsol-term/ (~1,490 LOC · 11 tests)  portable-pty + vt100 emulator, OSC 0/2/7/52 callbacks, CSI ? 2026 coalescing, key->byte encoder
├── konsol-acp/  (~1,280 LOC ·  2 tests)  ACP v1 JSON-RPC stdio client, mcpServers, session/load resume, permissions, scoped fs
├── konsol-mcp/  (~3,700 LOC · 15 tests)  Streamable HTTP MCP (42 tools), ?task=&token= identity, /hooks/event, stdio bridge
├── konsol-ui/   (~5,400 LOC · 14 tests)  Pure ratatui rendering: accent theming, Action Ribbon, Projects/Orchestration/Comms UI, Settings/FolderPicker/ToolbarEditor dialogs, PTY & ACP views
└── konsol/      (~20,400 LOC · 47 tests) CLI, config, clipboard, plugins, models, projects/settings/toolbar controller, App, Orchestration/Comms, token auth, DAG, verify gate, worktree+merge, StateStore
```

Total: **6 crates**, **~34,500 lines of Rust**, **42 MCP tools**, **97 automated tests**.

---

## 3. MCP Tools (42) & Webhook Endpoint

| Group | Tools |
|---|---|
| State (7) | `konsol_get_state`, `tab_list`, `task_list`, `task_get`, `task_wait`, `worktree_list`, `git_diff` |
| UI & Action Ribbon (10) | `ui_add_widget`, `ui_update_widget`, `ui_remove_widget`, `ui_clear_panel`, `ui_set_panel_title`, `action_invoke`, `notify`, **`toolbar_get`**, **`toolbar_upsert_button`**, **`toolbar_remove_button`** |
| Tabs & Terminals (9) | `tab_create`, `tab_select`, `tab_rename`, `tab_close`, `terminal_send`, `terminal_key`, `terminal_read`, `terminal_wait`, `terminal_interrupt` |
| Orchestration (9) | `task_create`, `task_orchestrate`, `delegate_task`, **`task_complete`**, **`task_verify`**, `task_send` (`auto`/`steer`/`queue`), `task_interrupt`, `task_cancel` (`cascade`), `task_set_status` |
| ACP Permissions (2) | **`permission_list`**, **`permission_respond`** |
| Messaging (2) | `message_send`, `message_inbox` |
| Git (3) | `worktree_create`, **`worktree_merge`**, `worktree_remove` |

- **Per-task identity & token auth:** `/mcp?task=<id>&tab=<id>&token=<tok>` or `X-Konsol-Task-Id` / `X-Konsol-Tab-Id` / `X-Konsol-Token` headers automatically populate `task`, `from`, `parent`, and `tab`, verify per-task tokens, and enforce ownership (tasks may only mutate themselves, their descendants, or — for same-orchestration Leads — team tasks).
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
cargo test --workspace                                   # 97 / 97 passed
cargo build --release                                    # release binary verified
```

| Crate | Tests | Key Coverage |
|---|---|---|
| `konsol-core` | 8 | Widget/action validation, role/policy/runtime parsing, slug/id utilities |
| `konsol-term` | 11 | Real `/bin/sh` PTY I/O, Ctrl+C, resize, `OSC 0/2` title, `OSC 7` CWD change, split `CSI ? 2026` sync frames, `OSC 52` clipboard decoding, key encoding |
| `konsol-acp` | 2 | Path traversal protection + real Python mock ACP subprocess (`initialize`, `session/new` with `mcpServers`, `session/prompt`, `session/request_permission`) |
| `konsol-mcp` | 15 | MCP protocol, 42 tool schemas, `/mcp?task=...&token=...` caller identity, `/hooks/event`, stdio bridge |
| `konsol-ui` | 14 | Wrapping, widgets, left nav `Projects` + nested orchestrations (`acp`/`!N` badges), Unicode block-logo & wide-glyph terminal rendering, ACP transcript + prompt input rendering |
| `konsol` | 47 | Settings dialog (`Cmd+Shift+P`, 8 accent presets + custom `#RRGGBB`, Plugins jump), dynamic 1–3 line customizable Action Ribbon (`toolbar_get`/`toolbar_upsert_button`/`toolbar_remove_button`, TUI art tile click execution), `Projects` sidebar (recent 4 + 2-space nested orchestrations, macOS-safe Folder Picker, `≡ List`, Project Overview), per-agent color picker & brand defaults, Orchestration & Agent Comms UI, Plugins overlay, drag-to-select clipboard copy, live searchable `Model` discovery, Antigravity `mcp_config.json` upsert, interactive trust-gate guard, universal `~/.konsol/` persistence, per-task token auth, worktree + `worktree_merge`, transitive DAG `depends_on`, single `verify_cmd` gate, ACP permission policy, `/hooks/event`, Quit dialog & process-group shutdown |

---

*Snapshot as of December 20, 2026: 6 crates, ~34,500 lines of Rust, 42 MCP tools + `/hooks/event`, Settings & dynamic accent theming, Global/Project customizable Action Ribbon (1–3 line TUI art), Projects hierarchy & macOS-safe Folder Picker, hybrid ACP v1 + PTY orchestration, per-task token auth, ACP Plugins installer, native clipboard & selection, live model discovery, Agent Comms UI, 97 tests passing, zero clippy warnings, release binary ready.*
