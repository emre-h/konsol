//! Konsol — MCP-customisable terminal workspace and coding-agent orchestrator.

mod agent_link;
mod app;
mod attention;
mod awake;
mod checkpoints;
mod clipboard;
mod color_picker;
mod commands;
mod config;
mod conversations;
mod copied;
mod desktop_notify;
mod drops;
mod editor;
mod extras;
mod features;
mod files;
mod find;
mod github;
mod kept;
mod manage;
mod models;
mod orchestration;
mod palette;
mod plugins;
mod projects;
mod remotes;
mod run_shells;
mod schedules;
mod shared;
mod shell_link;
mod store;
mod sysmon;
mod text_input;
mod updates;
mod usage;
mod wheel;
mod worktree;
mod worktree_setup;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use crossterm::cursor::Show;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, EventStream, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use konsol_acp::AcpEvent;
use konsol_core::{CommandBus, Tone, expand_tilde};
use konsol_mcp::{McpState, bridge, serve, tools::all_tools};
use konsol_term::TerminalEvent;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc::unbounded_channel;

use crate::app::{App, AppSignal};
use crate::config::{Config, InstanceInfo, orchestrations_dir, state_dir};
use crate::store::StateStore;

struct McpRestartOutcome {
    generation: u64,
    enabled: bool,
    requested_port: u16,
    server: Option<konsol_mcp::RunningServer>,
    url: Option<String>,
    port: Option<u16>,
    err: Option<String>,
}

#[derive(Parser, Debug)]
#[command(
    name = "konsol",
    version,
    about = "Konsol — MCP-customisable terminal workspace & coding-agent orchestrator",
    disable_help_subcommand = true
)]
struct Cli {
    /// Working directory for the initial tab (defaults to the current directory)
    #[arg(short = 'C', long = "cwd", value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Override the MCP HTTP port from the config file
    #[arg(long = "mcp-port", value_name = "PORT")]
    mcp_port: Option<u16>,
    /// Do not start the MCP server
    #[arg(long = "no-mcp")]
    no_mcp: bool,
    #[command(subcommand)]
    command: Option<Command>,
    /// Command to run in the first tab, e.g. `konsol -- opencode`
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    initial: Vec<String>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print the MCP endpoint URL of the running Konsol instance
    McpUrl,
    /// Bridge stdio MCP (newline-delimited JSON-RPC) to a running instance
    McpBridge {
        /// Endpoint URL; defaults to the running instance's URL
        #[arg(long)]
        url: Option<String>,
    },
    /// Inspect the configuration file
    Config {
        #[command(subcommand)]
        cmd: Option<ConfigCmd>,
    },
    /// Inspect or clear persisted orchestration state
    State {
        #[command(subcommand)]
        cmd: Option<StateCmd>,
    },
    /// Print environment, config and agent availability diagnostics
    Doctor,
}

#[derive(Subcommand, Debug)]
enum StateCmd {
    /// Print the persisted state snapshot path
    Path,
    /// Print the last persisted state snapshot JSON
    Show,
    /// Clear persisted state snapshot and event log
    Clear,
}

#[derive(Subcommand, Debug)]
enum ConfigCmd {
    /// Print the config file path
    Path,
    /// Print the effective configuration
    Show,
    /// Create the config file with defaults if it does not exist
    Init,
}

/// Hidden first argument that makes this process a terminal keeper.
#[cfg(unix)]
const KEEPER_ARG: &str = "keep-terminal";

fn main() {
    // Before anything else, as a keeper must stay small.
    #[cfg(unix)]
    if std::env::args_os().nth(1).is_some_and(|a| a == KEEPER_ARG) {
        let code = i32::from(konsol_term::keeper::run().is_err());
        std::process::exit(code);
    }
    run_cli();
}

#[cfg(unix)]
fn keeper(state: &Path) -> Option<konsol_term::keeper::Keeper> {
    // An update replaces the file, but this process can still be started.
    let program = std::env::current_exe()
        .ok()
        .filter(|path| path.exists())
        .or_else(|| cfg!(target_os = "linux").then(|| PathBuf::from("/proc/self/exe")))?;
    Some(konsol_term::keeper::Keeper {
        program,
        args: vec![KEEPER_ARG.to_string()],
        dir: state.join("terminals"),
    })
}

#[tokio::main]
async fn run_cli() {
    let cli = Cli::parse();
    if let Err(err) = run(cli).await {
        eprintln!("konsol: {err:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    match &cli.command {
        Some(Command::McpUrl) => {
            let info = InstanceInfo::read()?;
            match info.url {
                Some(url) => {
                    println!("{url}");
                    Ok(())
                }
                None => bail!("the running konsol instance has the MCP server disabled"),
            }
        }
        Some(Command::McpBridge { url }) => {
            let info = InstanceInfo::read().ok();
            let operator_token = info.as_ref().and_then(|i| i.operator_token.clone());
            let url = match url {
                Some(url) => url.clone(),
                None => info.and_then(|i| i.url).ok_or_else(|| {
                    anyhow!("no MCP endpoint in the running instance; is konsol running?")
                })?,
            };
            bridge::run_stdio_bridge_with_operator_token(url, operator_token).await
        }
        Some(Command::Config { cmd }) => run_config(cmd.as_ref()),
        Some(Command::State { cmd }) => run_state(cmd.as_ref()),
        Some(Command::Doctor) => run_doctor(),
        None => run_tui(cli).await,
    }
}

fn run_config(cmd: Option<&ConfigCmd>) -> Result<()> {
    let path = Config::path()?;
    match cmd {
        None | Some(ConfigCmd::Path) => {
            println!("{}", path.display());
            Ok(())
        }
        Some(ConfigCmd::Show) => {
            let (cfg, path) = Config::load_or_init()?;
            println!("# {}", path.display());
            print!("{}", toml::to_string_pretty(&cfg)?);
            Ok(())
        }
        Some(ConfigCmd::Init) => {
            if path.exists() {
                println!("{} (already exists)", path.display());
            } else {
                Config::default().save_to(&path)?;
                println!("{}", path.display());
            }
            Ok(())
        }
    }
}

fn run_state(cmd: Option<&StateCmd>) -> Result<()> {
    let store = StateStore::with_orchestrations_dir(&state_dir(), &orchestrations_dir());
    match cmd {
        None | Some(StateCmd::Path) => {
            println!("{}", store.snapshot_path().display());
            println!("{}", store.orchestrations_dir().display());
            Ok(())
        }
        Some(StateCmd::Show) => match store.load_snapshot()? {
            Some(state) => {
                println!("{}", serde_json::to_string_pretty(&state)?);
                Ok(())
            }
            None => {
                println!(
                    "no persisted state found at {}",
                    store.snapshot_path().display()
                );
                Ok(())
            }
        },
        Some(StateCmd::Clear) => {
            store.clear()?;
            println!("cleared {}", store.snapshot_path().display());
            Ok(())
        }
    }
}

fn command_on_path(program: &str) -> bool {
    let program = program.trim();
    if program.is_empty() {
        return true;
    }
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// Process ids are reused, so a leftover instance file may name any program.
fn process_is_konsol(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        Ok(name) => name.trim() == "konsol",
        // Without /proc (macOS) ask `ps`.
        Err(_) => std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &pid.to_string()])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("konsol")),
    }
}

fn run_doctor() -> Result<()> {
    let cfg_path = Config::path()?;
    let (cfg, _) = Config::load_or_init()?;
    let info = InstanceInfo::read().ok();
    println!("konsol {}", env!("CARGO_PKG_VERSION"));
    println!("config     {}", cfg_path.display());
    println!("state dir  {}", state_dir().display());
    println!("orchs dir  {}", orchestrations_dir().display());
    println!(
        "instance   {}",
        match &info {
            Some(info) => match &info.url {
                Some(url) => format!("pid {} · {url} · {}", info.pid, info.cwd),
                None => format!("pid {} · MCP disabled · {}", info.pid, info.cwd),
            },
            None => "not running".to_string(),
        }
    );
    let git_ok = std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    println!(
        "git        {}",
        if git_ok {
            "available"
        } else {
            "NOT FOUND (worktree orchestration needs git)"
        }
    );
    println!("shell      {}", cfg.shell());
    println!("worktrees  {}", cfg.worktree_root().display());
    println!(
        "runtime    default={} · permission_policy={} · auto_verify={} · persist_state={}",
        cfg.default_runtime.as_str(),
        cfg.default_permission_policy.as_str(),
        cfg.auto_verify,
        cfg.persist_state
    );
    println!(
        "mcp        {}:{} ({}), {} tools + /hooks/event",
        cfg.mcp.host,
        cfg.mcp.port,
        if cfg.mcp.enabled {
            "enabled"
        } else {
            "disabled"
        },
        all_tools().len()
    );
    println!("agents:");
    for (name, agent) in &cfg.agents {
        let (label, available) = if agent.is_shell_like() {
            ("$SHELL".to_string(), true)
        } else {
            let cmd = if command_on_path(&agent.command) {
                agent.command.clone()
            } else if name == "antigravity"
                && agent.command == "antigravity"
                && command_on_path("agy")
            {
                "agy".to_string()
            } else if name == "antigravity"
                && agent.command == "agy"
                && command_on_path("antigravity")
            {
                "antigravity".to_string()
            } else {
                agent.command.clone()
            };
            let ok = command_on_path(&cmd);
            (cmd, ok)
        };
        let acp_info = match &agent.acp_command {
            Some(cmd) if !cmd.trim().is_empty() => {
                let ok = command_on_path(cmd);
                let args = if agent.acp_args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", agent.acp_args.join(" "))
                };
                format!("acp:{cmd}{args} ({})", if ok { "found" } else { "missing" })
            }
            _ => "acp:none".to_string(),
        };
        println!(
            "  {name:<12} {:<14} {:<7}  {:<28}  {}",
            label,
            if available { "found" } else { "missing" },
            acp_info,
            agent.description
        );
    }
    Ok(())
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Set when we pushed the kitty keyboard enhancement flags, so we can pop them.
static KEYBOARD_ENHANCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn restore_terminal() {
    if KEYBOARD_ENHANCED.swap(false, std::sync::atomic::Ordering::SeqCst) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture,
        LeaveAlternateScreen,
        Show
    );
}

fn setup_logging(state: &Path) -> Option<PathBuf> {
    let _ = std::fs::create_dir_all(state);
    let log_path = state.join("konsol.log");
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("konsol=info,warn"));
    let path_for_writer = log_path.clone();
    let result = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(move || -> Box<dyn Write + Send> {
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path_for_writer)
            {
                Ok(file) => Box::new(file),
                Err(_) => Box::new(std::io::sink()),
            }
        })
        .try_init();
    if result.is_ok() { Some(log_path) } else { None }
}

/// At most about 60 frames per second.
const MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Make the next draw write every cell, without clearing the screen (which
/// would flicker). Only the colors are poisoned: ratatui also compares symbols
/// to decide about the second half of wide emoji.
fn invalidate_frame<B: ratatui::backend::Backend>(terminal: &mut Terminal<B>) {
    let buffer = terminal.current_buffer_mut();
    buffer.reset();
    for cell in &mut buffer.content {
        cell.fg = ratatui::style::Color::Rgb(1, 2, 3);
        cell.modifier = ratatui::style::Modifier::HIDDEN | ratatui::style::Modifier::RAPID_BLINK;
    }
    terminal.swap_buffers();
}

async fn run_tui(cli: Cli) -> Result<()> {
    let cwd = match &cli.cwd {
        Some(dir) => {
            let expanded = expand_tilde(&dir.to_string_lossy());
            if !expanded.is_dir() {
                bail!("--cwd directory does not exist: {}", expanded.display());
            }
            expanded
        }
        None => std::env::current_dir().context("cannot determine current directory")?,
    };

    let (mut cfg, _) = Config::load_or_init()?;
    if let Some(port) = cli.mcp_port {
        cfg.mcp.port = port;
    }
    if cli.no_mcp {
        cfg.mcp.enabled = false;
    }

    let state = state_dir();
    let _ = std::fs::create_dir_all(&state);
    let log_path = setup_logging(&state);
    tracing::info!(
        "konsol {} starting in {}",
        env!("CARGO_PKG_VERSION"),
        cwd.display()
    );

    let (bus, mut cmd_rx) = CommandBus::channel(128);
    let (term_tx, mut term_rx) = unbounded_channel::<TerminalEvent>();
    let (acp_tx, mut acp_rx) = unbounded_channel::<AcpEvent>();
    let (signal_tx, mut signal_rx) = unbounded_channel::<AppSignal>();

    let operator_token = crate::store::random_token();
    let mut running_server = None;
    let mut mcp_error: Option<String> = None;
    if cfg.mcp.enabled {
        let mcp_state = McpState::new(bus.clone(), env!("CARGO_PKG_VERSION"))
            .with_operator_token(Some(operator_token.clone()));
        match serve(mcp_state, &cfg.mcp.host, cfg.mcp.port).await {
            Ok(server) => {
                tracing::info!("MCP server listening on {}", server.url);
                running_server = Some(server);
            }
            Err(err) => {
                tracing::warn!("MCP server failed to start: {err:#}");
                mcp_error = Some(err.to_string());
            }
        }
    }
    let mcp_url = running_server.as_ref().map(|s| s.url.clone());

    let mut instance = InstanceInfo {
        pid: std::process::id(),
        url: mcp_url.clone(),
        port: running_server.as_ref().map(|s| s.port),
        cwd: cwd.to_string_lossy().into_owned(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_at: chrono::Local::now().to_rfc3339(),
        operator_token: Some(operator_token.clone()),
    };
    // Two running instances must not continue the same conversations.
    let other_instance = InstanceInfo::read()
        .is_ok_and(|other| other.pid != instance.pid && process_is_konsol(other.pid));
    if let Err(err) = instance.write() {
        tracing::warn!("could not write instance file: {err:#}");
    }

    let mut app = App::new(
        cfg,
        cwd,
        mcp_url,
        term_tx.clone(),
        acp_tx.clone(),
        signal_tx.clone(),
    );
    app.mcp_actual_port = running_server.as_ref().map(|s| s.port);
    app.update_color_depth();
    // Reading a CLI's help takes up to a second; do it before a tab needs it.
    let programs: Vec<String> = app
        .cfg
        .agents
        .iter()
        .filter(|(name, _)| {
            agent_link::AgentKind::from_name(Some(app.agent_family(name))).is_some()
        })
        .map(|(name, agent)| app.resolve_agent_command(name, &agent.command))
        .filter(|program| app.program_available(program))
        .collect();
    std::thread::spawn(move || {
        for program in programs {
            agent_link::cli_help(&program);
        }
    });
    app.attach_store(StateStore::with_orchestrations_dir(
        &state,
        &orchestrations_dir(),
    ));
    let saved_tabs = app.restore_persisted_state();
    app.load_schedules(crate::config::konsol_home_dir().join("schedules.json"));
    app.prewarm_models();
    if let Some(err) = mcp_error {
        app.toast(format!("MCP server failed: {err}"), Tone::Danger);
    }
    let initial = if cli.initial.is_empty() {
        None
    } else {
        Some((cli.initial[0].clone(), cli.initial[1..].to_vec()))
    };
    app.load_project_env(crate::config::konsol_home_dir().join("project-env.json"));
    #[cfg(unix)]
    {
        app.keeper = keeper(&state);
    }
    let kept = app.kept_terminals();
    std::thread::spawn(move || agent_link::sweep_stale_links(&kept));
    let other_instance = other_instance || app.store.as_ref().is_some_and(|s| !s.own_session());
    let restored = if other_instance {
        0
    } else {
        app.restore_tabs(saved_tabs)
    };
    if !other_instance {
        app.restore_editor();
    }
    if restored == 0 || initial.is_some() {
        app.open_initial(initial);
    }

    // --- Enter the alternate screen ------------------------------------
    enable_raw_mode().context("failed to enable raw mode")?;
    let _guard = TerminalGuard;
    let main_thread_id = std::thread::current().id();
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == main_thread_id {
            // Only a main-thread panic should tear down the alternate screen;
            // background reader/worker panics must not corrupt the live TUI.
            tracing::error!("panic: {info}");
            restore_terminal();
            previous_hook(info);
        } else {
            tracing::error!("background thread panic (TUI left intact): {info}");
        }
    }));
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste,
        EnableFocusChange
    )
    .context("failed to initialize the terminal")?;
    // Ask supporting terminals (kitty protocol: kitty, Ghostty, WezTerm,
    // iTerm2, foot, ...) to disambiguate Esc and modified keys. That is what
    // makes Ctrl+Esc distinguishable from a plain Esc. Unsupported terminals
    // simply ignore the sequence.
    if execute!(
        stdout,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok()
    {
        KEYBOARD_ENHANCED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("failed to create the terminal backend")?;
    terminal.clear().ok();

    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Only polled while a selection is dragged past the edge of the pane.
    let mut autoscroll = tokio::time::interval(Duration::from_millis(40));
    autoscroll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_frame = std::time::Instant::now() - MIN_FRAME_INTERVAL;
    let mut draw_now = false;
    let mut repaint = false;
    let mut sigint = Box::pin(tokio::signal::ctrl_c());
    let (mcp_restart_tx, mut mcp_restart_rx) = unbounded_channel::<McpRestartOutcome>();
    let mut mcp_restart_gen: u64 = 0;
    let mut force_full_redraw = true;
    // A full redraw is reserved for explicit/rare events (FocusGained, Resize
    // and the manual Ctrl+B L refresh shortcut) so normal typing, clicking,
    // dragging and wheel scrolling never incur a full-screen clear/flicker.

    loop {
        if let Some((enabled, host, port)) = app.pending_mcp_restart.take() {
            mcp_restart_gen = mcp_restart_gen.wrapping_add(1);
            let generation = mcp_restart_gen;
            // Stop/bind in a background task so the TUI event loop keeps
            // servicing in-flight MCP commands while the old server drains.
            let old_server = running_server.take();
            let tx = mcp_restart_tx.clone();
            let bus = bus.clone();
            let operator_token = operator_token.clone();
            tokio::spawn(async move {
                if let Some(old) = old_server {
                    old.stop().await;
                }
                if enabled {
                    let mcp_state = McpState::new(bus, env!("CARGO_PKG_VERSION"))
                        .with_operator_token(Some(operator_token));
                    match serve(mcp_state, &host, port).await {
                        Ok(server) => {
                            tracing::info!("MCP server restarted on {}", server.url);
                            let url = server.url.clone();
                            let actual_port = server.port;
                            let _ = tx.send(McpRestartOutcome {
                                generation,
                                enabled: true,
                                requested_port: port,
                                server: Some(server),
                                url: Some(url),
                                port: Some(actual_port),
                                err: None,
                            });
                        }
                        Err(err) => {
                            tracing::warn!("MCP server restart failed: {err:#}");
                            let _ = tx.send(McpRestartOutcome {
                                generation,
                                enabled: true,
                                requested_port: port,
                                server: None,
                                url: None,
                                port: None,
                                err: Some(err.to_string()),
                            });
                        }
                    }
                } else {
                    tracing::info!("MCP server stopped via Settings");
                    let _ = tx.send(McpRestartOutcome {
                        generation,
                        enabled: false,
                        requested_port: port,
                        server: None,
                        url: None,
                        port: None,
                        err: None,
                    });
                }
            });
        }
        let full_redraw = force_full_redraw || app.needs_full_redraw;
        if app.needs_full_redraw {
            app.needs_full_redraw = false;
        }
        // Bursts of output or input share a frame; the timer below makes sure
        // that the last change is always drawn.
        let frame_due = draw_now || last_frame.elapsed() >= MIN_FRAME_INTERVAL;
        if full_redraw || (app.needs_draw && frame_due) {
            app.needs_draw = false;
            draw_now = false;
            if repaint {
                repaint = false;
                invalidate_frame(&mut terminal);
            }
            if full_redraw {
                force_full_redraw = false;
                // Keep clear + full frame atomic on terminals that support
                // synchronized updates (Ghostty, kitty, WezTerm, iTerm2...).
                let _ = execute!(io::stdout(), BeginSynchronizedUpdate);
                if let Ok(size) = terminal.size() {
                    let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
                    let _ = terminal.resize(area);
                }
            }
            let draw_result = app.draw(&mut terminal);
            if full_redraw {
                let _ = execute!(io::stdout(), EndSynchronizedUpdate);
            }
            if let Err(err) = draw_result {
                tracing::error!("draw failed: {err:#}");
                return Err(err).context("failed to draw the TUI");
            }
            last_frame = std::time::Instant::now();
        }
        if app.should_quit {
            break;
        }
        tokio::select! {
            biased;
            Some(outcome) = mcp_restart_rx.recv() => {
                let McpRestartOutcome {
                    generation,
                    enabled,
                    requested_port,
                    server,
                    url,
                    port,
                    err,
                } = outcome;
                if generation != mcp_restart_gen {
                    // A newer restart was requested; tear down this stale
                    // server instead of overwriting the latest endpoint.
                    if let Some(server) = server {
                        tokio::spawn(async move {
                            server.stop().await;
                        });
                    }
                    continue;
                }
                if let Some(server) = server {
                    running_server = Some(server);
                }
                if enabled && err.is_none() {
                    instance.url = url.clone();
                    instance.port = port;
                } else {
                    instance.url = None;
                    instance.port = None;
                }
                let _ = instance.write();
                app.on_mcp_server_restarted(enabled, requested_port, url, port, err);
                app.needs_draw = true;
            }
            // User input goes before output: a busy agent must not block keys,
            // selecting or scrolling.
            Some(event) = events.next() => {
                match event {
                    Ok(crossterm::event::Event::FocusLost) => app.window_focused = false,
                    Ok(crossterm::event::Event::FocusGained) => {
                        app.window_focused = true;
                        force_full_redraw = true;
                        app.needs_draw = true;
                    }
                    Ok(crossterm::event::Event::Resize(cols, rows)) => {
                        force_full_redraw = true;
                        app.handle_event(crossterm::event::Event::Resize(cols, rows));
                        app.drain_pending().await;
                        app.needs_draw = true;
                    }
                    Ok(event) => {
                        let mouse = match &event {
                            crossterm::event::Event::Mouse(m) => Some(m.kind),
                            _ => None,
                        };
                        for event in drops::gather(event, &mut events).await {
                            app.handle_event(event);
                            app.drain_pending().await;
                        }
                        // A click also heals a possibly stale screen, by writing
                        // every cell again without clearing first.
                        repaint |= matches!(mouse, Some(crossterm::event::MouseEventKind::Down(_)));
                        if matches!(mouse, Some(crossterm::event::MouseEventKind::Moved)) {
                            // Konsol has no hover effects; a program that reacts
                            // to the mouse causes a frame with its output.
                            app.background_dirty = true;
                        } else {
                            app.needs_draw = true;
                        }
                        // Rows must be seen to be copied, so never skip one.
                        draw_now |= app.selecting_mouse;
                    }
                    Err(err) => tracing::warn!("terminal event error: {err}"),
                }
            }
            _ = tokio::time::sleep_until((last_frame + MIN_FRAME_INTERVAL).into()),
                if app.needs_draw => {}
            _ = autoscroll.tick(), if app.autoscroll_step() != 0 => {
                app.autoscroll_selection();
                draw_now = true;
            }
            Some(signal) = signal_rx.recv() => {
                app.handle_signal(signal);
                app.drain_pending().await;
                app.needs_draw = true;
            }
            Some(acp_event) = acp_rx.recv() => {
                app.handle_acp_event(acp_event);
                while let Ok(more) = acp_rx.try_recv() {
                    app.handle_acp_event(more);
                }
                app.drain_pending().await;
            }
            Some(envelope) = cmd_rx.recv() => {
                app.handle_envelope(envelope).await;
                app.drain_pending().await;
                app.needs_draw = true;
            }
            Some(event) = term_rx.recv() => {
                app.handle_terminal_event(event);
                while let Ok(more) = term_rx.try_recv() {
                    app.handle_terminal_event(more);
                }
                app.drain_pending().await;
            }
            _ = tick.tick() => {
                if app.on_tick() {
                    app.drain_pending().await;
                    app.needs_draw = true;
                }
            }
            _ = &mut sigint => {
                app.should_quit = true;
            }
        }
    }

    // --- Shut down cleanly ---------------------------------------------
    app.back_up();
    app.persist_state_now(Some("shutdown"), None);
    app.shutdown_all().await;
    restore_terminal();
    InstanceInfo::remove();
    if let Some(server) = running_server {
        server.stop().await;
    }
    tracing::info!("konsol exiting");
    if let Some(log_path) = log_path {
        let _ = log_path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_subcommands_and_initial_command() {
        let cli = Cli::try_parse_from(["konsol", "--", "opencode", "--model", "x"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.initial, vec!["opencode", "--model", "x"]);

        let cli = Cli::try_parse_from([
            "konsol",
            "-C",
            "/tmp",
            "--no-mcp",
            "--mcp-port",
            "9999",
            "--",
            "claude",
        ])
        .unwrap();
        assert!(cli.no_mcp);
        assert_eq!(cli.mcp_port, Some(9999));
        assert_eq!(cli.initial, vec!["claude"]);

        let cli = Cli::try_parse_from(["konsol", "mcp-url"]).unwrap();
        assert!(matches!(cli.command, Some(Command::McpUrl)));

        let cli =
            Cli::try_parse_from(["konsol", "mcp-bridge", "--url", "http://127.0.0.1:7777/mcp"])
                .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::McpBridge { url: Some(_) })
        ));

        let cli = Cli::try_parse_from(["konsol", "config", "show"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Config {
                cmd: Some(ConfigCmd::Show)
            })
        ));
    }

    #[test]
    fn invalidated_frame_rewrites_every_cell_and_heals_the_screen() {
        use ratatui::{backend::TestBackend, buffer::Buffer, layout::Rect, widgets::Paragraph};
        let text = "plain 世界 🚀 ⚙️ x\n\n  indented";
        let mut terminal = Terminal::new(TestBackend::new(24, 4)).unwrap();
        let draw = |t: &mut Terminal<TestBackend>| {
            t.draw(|f| f.render_widget(Paragraph::new(text), f.area()))
                .unwrap();
        };
        draw(&mut terminal);
        let expected = terminal.backend().buffer().clone();
        // Another program scribbled over the screen.
        let area = Rect::new(0, 0, 24, 4);
        let junk = Buffer::filled(area, ratatui::buffer::Cell::new("#"));
        let cells = area.positions().map(|p| (p.x, p.y, &junk[p]));
        ratatui::backend::Backend::draw(terminal.backend_mut(), cells).unwrap();
        draw(&mut terminal);
        assert_ne!(terminal.backend().buffer(), &expected);
        invalidate_frame(&mut terminal);
        draw(&mut terminal);
        let healed = terminal.backend().buffer();
        for p in area.positions() {
            // The second half of a wide glyph belongs to the glyph.
            let wide_tail =
                p.x > 0 && konsol_ui::text::str_width(expected[(p.x - 1, p.y)].symbol()) > 1;
            if !wide_tail {
                assert_eq!(healed[p], expected[p], "{p}");
            }
        }
    }
}
