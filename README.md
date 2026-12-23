# Konsol

**Your shells and coding agents side by side in one terminal window.**

Konsol runs Claude Code, OpenCode, Codex, Antigravity and normal shells in tabs, and lets agents work together on a project. It is a single program for Linux and macOS, written in Rust.

![Konsol workspace](examples/example-ss-1.png)

[Install](#install) · [First steps](#first-steps) · [Features](#features) · [Shortcuts](#shortcuts) · [Settings](#settings) · [Agents and MCP](#agents-and-mcp) · [Limits](#good-to-know) · [Development](#development)

## Install

**Linux and macOS** (x86_64 and arm64):

```bash
curl -fsSL https://raw.githubusercontent.com/emre-h/konsol/main/install.sh | sh
```

This checks the download and installs to `~/.local/bin`. Set `KONSOL_BIN` for another folder.

**Homebrew:**

```bash
brew tap emre-h/konsol https://github.com/emre-h/konsol
brew install emre-h/konsol/konsol
```

**Debian and Ubuntu** (22.04 or newer):

```bash
curl -fLO "https://github.com/emre-h/konsol/releases/latest/download/konsol-$(dpkg --print-architecture).deb"
sudo apt install "./konsol-$(dpkg --print-architecture).deb"
```

**From source** (Rust 1.88 or newer):

```bash
cargo install --path crates/konsol
```

### Updates

Konsol looks for a new release after the start and every 6 hours, and asks before it installs one. Your shells and agents keep running; the next start uses the new version.

This works when Konsol was installed with the script. With Homebrew use `brew upgrade konsol`, with Debian install the new package.

## First steps

```bash
konsol              # start in the current folder
konsol -C ~/proj    # start in another folder
konsol -- claude    # run a command in the first tab
```

1. `Ctrl+B` then `c` opens a shell, `Ctrl+B` then `o` opens an agent.
2. Add a project at the left to get its own shells, files and buttons.
3. `Ctrl+B` then `f` finds everything else: tabs, commands and past conversations.

The mouse works everywhere. `Ctrl+B` then `?` shows the help.

## Features

The short version; [all details](docs/FEATURES.md) are on their own page.

### Terminals

- **Tabs that survive** — After a crash or a closed window the next Konsol takes over the running shells and agents.
- **Scrollbar** — Click or drag the right border. It also scrolls programs that fill the screen, such as Claude Code.
- **Clipboard history** — The **Clipboard** button lists the last 50 copied texts. It is only kept in memory.
- **Files and pictures** — Drag them onto a shell or an agent, or paste a copied picture with `Ctrl+V`.
- **Search and links** — Search the text of a tab, list its links, or open one with `Ctrl+click`.
- **Remote** — Save SSH and SFTP connections and open them as tabs.

### Projects

- **Shells and files** — Each project lists its own shells and files. Files can be created, renamed and deleted there.
- **Editor** — Mouse, undo, find and replace, and colors for about 30 languages. Unsaved text survives a crash.
- **Action buttons** — Buttons for your commands, in general or for one project. A button uses its shell again and shows whether the command runs, worked or failed.
- **Project variables** — Environment variables for the shells and agents of a project.
- **GitHub** — Pull requests, issues and failed checks through the `gh` program. An issue can become a task for an agent.

### Agents

- **Waiting agents** — A tab gets a `!` when its agent is done or has a question. You also get a desktop notification when you are elsewhere.
- **Undo a turn** — Put the files back to where they were before an agent changed them.
- **Past conversations** — Find and continue conversations of Claude Code and Codex.
- **Usage** — See how much of your plan each agent has used.
- **Second account** — Add another Claude Code or Codex account and switch to it when a plan is used up.
- **Schedules** — Start tasks at fixed times while Konsol is open.
- **Keep awake** — The computer does not go to sleep while an agent works.

### Teams of agents

- **Orchestrations** — Rooms with a goal and several agents. Each has a role, a model and its own color.
- **Messages** — Agents write to each other. You read along and write to the lead, to one agent or to all.
- **Tasks** — Tasks can wait for each other, run in their own Git worktree and be checked by a command such as your tests.
- **Worktree cleanup** — Remove finished worktrees at once. Work that is not merged stays.
- **Approvals** — In Auto mode normal work needs no approval; critical commands such as `sudo` or `git push` still ask.

### Look and window

- **Settings with pages** — Every setting is explained where you change it.
- **Colors** — Choose the accent, side bars and background with a color picker.
- **System monitor** — CPU, memory and GPU in the top bar, and what each task uses.

## Shortcuts

Press `Ctrl+B`, let go, then press the key.

| Key | Action |
|---|---|
| `c` / `o` | New shell / new agent |
| `1`–`9`, `n`, `p` | Go to a tab, next, previous |
| `x` / `r` | Close / rename the tab |
| `f` | Search everything |
| `w` | Next agent that waits for you |
| `/` / `k` | Search this tab / list its links |
| `v` | Editor |
| `Y` | Clipboard history |
| `u` | Undo a turn |
| `g` / `s` / `e` | GitHub / schedules / agent accounts |
| `i` / `W` | Waiting prompts / clean up worktrees |
| `z` | Hide or show the side bars |
| `,` / `?` / `q` | Settings / help / quit |

[All shortcuts](docs/SHORTCUTS.md), also for the editor and orchestrations.

## Settings

Open Settings with `Ctrl+B` then `,`. Extra features can be switched off there one by one. Everything is saved in `config.toml`; `konsol config` prints where it is.

[Configuration](docs/CONFIGURATION.md) has all options, the command line and how to add your own agents. If something does not work, start with `konsol doctor`.

## Agents and MCP

Konsol has its own MCP server on your computer. Agents use it to open tabs, start and hand over tasks, write messages and add buttons to the window.

Agents that you start in Konsol get it by themselves, also when you type `claude`, `opencode`, `codex` or `agy` in a shell. Their own configuration is not changed.

[MCP, agents and permissions](docs/MCP.md) lists the tools and shows how to connect other programs.

## Good to know

- Quitting Konsol ends its shells. The quit dialog asks whether the tabs open again at the next start; agents then continue their conversation.
- Terminals that lost their Konsol end after 24 hours.
- Undo skips ignored files and files over 10 MB, and goes back 30 days.
- Full-screen programs do not say how far they are scrolled, so the place of the scrollbar is an estimate there.
- Over SSH, files and pictures of your own computer cannot be dropped or pasted.
- Project variables are stored unencrypted in a file that only you can read.
- The editor has no line wrap and only one cursor.
- In tmux, desktop notifications need `focus-events on`.
- The macOS program is not notarized. After a download with the browser run `xattr -d com.apple.quarantine konsol` once.

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release
```

`development` and pull requests are tested on Linux and macOS. Each push to `main` publishes a release. [Architecture](docs/ARCHITECTURE.md) explains how the code is built.

## License

Copyright (C) 2026 Emre Harbutoğlu and contributors.

Konsol is free software under the [GNU Affero General Public License, version 3](LICENSE), without any warranty. Releases up to v0.1.2 were marked as MIT.
