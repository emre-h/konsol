//! Pseudo-terminal sessions with an embedded VT100 emulator.
//!
//! Each tab owns one [`TerminalHandle`]. The handle is cheap to clone and safe
//! to share: the reader thread feeds output into a `vt100::Parser`, the UI
//! renders from that parser's screen, and the MCP layer reads it as text.

pub mod encode;
#[cfg(unix)]
pub mod keeper;

use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result};
use crossterm::event::{KeyModifiers, MouseEventKind};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc::UnboundedSender;
use vt100::{Callbacks, MouseProtocolMode, Parser, Screen};

/// Notifications emitted by terminal background threads to the app loop.
#[derive(Debug, Clone)]
pub enum TerminalEvent {
    /// New bytes were parsed into the screen. Not repeated until
    /// [`TerminalHandle::expect_output`] is called.
    Output { terminal_id: String },
    /// The child process updated the terminal window title via OSC 0 or OSC 2.
    TitleChanged { terminal_id: String, title: String },
    /// The child process reported its current working directory via OSC 7.
    CwdChanged { terminal_id: String, cwd: PathBuf },
    /// The child process requested copying text to the clipboard via OSC 52.
    ClipboardCopy { terminal_id: String, text: String },
    /// A command that Konsol started in a shell began, or ended with a code.
    CommandState {
        terminal_id: String,
        ended: Option<i32>,
    },
    /// The child process exited.
    Exited {
        terminal_id: String,
        exit_code: Option<i32>,
        success: bool,
    },
}

/// VT100 parser callbacks that track OSC 0/2 window titles and answer standard
/// terminal capability/color/cursor queries so modern TUIs (OpenCode, Claude
/// Code, Codex, vim, htop) behave identically to native terminals.
struct TerminalCallbacks {
    terminal_id: String,
    events: UnboundedSender<TerminalEvent>,
    title: Option<String>,
    cwd: Option<PathBuf>,
    pending_replies: Vec<Vec<u8>>,
    /// The output is from the past: do not answer it or act on it again.
    past: Arc<AtomicBool>,
}

impl TerminalCallbacks {
    fn new(terminal_id: String, events: UnboundedSender<TerminalEvent>) -> Self {
        Self {
            terminal_id,
            events,
            title: None,
            cwd: None,
            pending_replies: Vec::new(),
            past: Arc::default(),
        }
    }

    fn take_replies(&mut self) -> Vec<Vec<u8>> {
        let replies = std::mem::take(&mut self.pending_replies);
        if self.past.load(Ordering::Relaxed) {
            return Vec::new();
        }
        replies
    }
}

fn sanitize_title(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.is_empty() {
        None
    } else {
        let clamped: String = cleaned.chars().take(120).collect();
        Some(clamped)
    }
}

fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if clean.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity((clean.len() * 3) / 4);
    let (chunks, rem) = clean.as_chunks::<4>();
    for c in chunks {
        let a = val(c[0])?;
        let b = val(c[1])?;
        out.push((a << 2) | (b >> 4));
        if c[2] != b'=' {
            let v2 = val(c[2])?;
            out.push((b << 4) | (v2 >> 2));
            if c[3] != b'=' {
                let v3 = val(c[3])?;
                out.push((v2 << 6) | v3);
            }
        }
    }
    if rem.len() >= 2 {
        let a = val(rem[0])?;
        let b = val(rem[1])?;
        out.push((a << 2) | (b >> 4));
        if rem.len() == 3 && rem[2] != b'=' {
            let v2 = val(rem[2])?;
            out.push((b << 4) | (v2 >> 2));
        }
    }
    Some(out)
}

impl Callbacks for TerminalCallbacks {
    fn set_window_title(&mut self, _screen: &mut Screen, title: &[u8]) {
        if let Some(clean) = sanitize_title(title)
            && self.title.as_deref() != Some(clean.as_str())
        {
            self.title = Some(clean.clone());
            let _ = self.events.send(TerminalEvent::TitleChanged {
                terminal_id: self.terminal_id.clone(),
                title: clean,
            });
        }
    }

    fn copy_to_clipboard(&mut self, _screen: &mut Screen, _ty: &[u8], data: &[u8]) {
        if !self.past.load(Ordering::Relaxed)
            && let Some(bytes) = base64_decode(data)
            && let Ok(text) = String::from_utf8(bytes)
            && !text.is_empty()
        {
            let _ = self.events.send(TerminalEvent::ClipboardCopy {
                terminal_id: self.terminal_id.clone(),
                text,
            });
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|s| s.first()).copied().unwrap_or(0);
        match (i1, i2, c) {
            // DSR: CSI 6 n (Cursor Position Report) / CSI 5 n (Operating Status)
            (None, None, 'n') if first == 6 => {
                let (r, col) = screen.cursor_position();
                self.pending_replies
                    .push(format!("\x1b[{};{}R", r + 1, col + 1).into_bytes());
            }
            (None, None, 'n') if first == 5 => {
                self.pending_replies.push(b"\x1b[0n".to_vec());
            }
            // Primary Device Attributes (DA1): CSI c / CSI 0 c
            (None, None, 'c') if first == 0 => {
                self.pending_replies.push(b"\x1b[?62;22c".to_vec());
            }
            // Secondary Device Attributes (DA2): CSI > c / CSI > 0 c
            (Some(b'>'), None, 'c') if first == 0 => {
                self.pending_replies.push(b"\x1b[>1;10;0c".to_vec());
            }
            // Kitty keyboard protocol query: CSI ? u
            (Some(b'?'), None, 'u') => {
                self.pending_replies.push(b"\x1b[?0u".to_vec());
            }
            // DECRQM private mode queries: CSI ? Pm $ p
            (Some(b'?'), Some(b'$'), 'p') => {
                let status = match first {
                    2026 => 2, // Synchronized output supported (currently reset)
                    2004 => {
                        if screen.bracketed_paste() {
                            1
                        } else {
                            2
                        }
                    }
                    1049 => {
                        if screen.alternate_screen() {
                            1
                        } else {
                            2
                        }
                    }
                    1000 | 1002 | 1003 | 1006 => 2,
                    _ => 0, // Not recognized
                };
                self.pending_replies
                    .push(format!("\x1b[?{first};{status}$y").into_bytes());
            }
            // XTWINOPS: CSI 18 t -> report terminal size in characters
            (None, None, 't') if first == 18 => {
                let (rows, cols) = screen.size();
                self.pending_replies
                    .push(format!("\x1b[8;{};{}t", rows.get(), cols.get()).into_bytes());
            }
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _screen: &mut Screen, params: &[&[u8]]) {
        // OSC 7: shell reports current working directory (`file://<host>/<path>`).
        if params.len() >= 2 && params[0] == b"7" {
            if let Some(cwd) = decode_osc7_path(params[1])
                && self.cwd.as_ref() != Some(&cwd)
            {
                self.cwd = Some(cwd.clone());
                let _ = self.events.send(TerminalEvent::CwdChanged {
                    terminal_id: self.terminal_id.clone(),
                    cwd,
                });
            }
            return;
        }
        if params.len() == 2 && params[0] == b"7337" {
            let text = String::from_utf8_lossy(params[1]);
            let ended = text.parse().ok();
            if ended.is_some() || text == "start" {
                let _ = self.events.send(TerminalEvent::CommandState {
                    terminal_id: self.terminal_id.clone(),
                    ended,
                });
            }
            return;
        }
        // Answer OSC 10/11/12 color queries so TUIs (OpenCode, Claude Code, Codex,
        // bat, delta) accurately detect dark background without stalling.
        if params.len() == 2 && params[1] == b"?" {
            match params[0] {
                b"10" => self
                    .pending_replies
                    .push(b"\x1b]10;rgb:e6e6/eded/f3f3\x1b\\".to_vec()),
                b"11" => self
                    .pending_replies
                    .push(b"\x1b]11;rgb:0d0d/1111/1717\x1b\\".to_vec()),
                b"12" => self
                    .pending_replies
                    .push(b"\x1b]12;rgb:e6e6/eded/f3f3\x1b\\".to_vec()),
                _ => {}
            }
        }
    }
}

fn decode_osc7_path(raw: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    let rest = text
        .strip_prefix("file://")
        .or_else(|| text.strip_prefix("FILE://"))?;
    // Strip optional hostname up to the first '/'.
    let slash_pos = rest.find('/')?;
    let encoded_path = &rest[slash_pos..];
    let bytes = encoded_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(val) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                decoded.push(val);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let path_str = String::from_utf8(decoded).ok()?;
    if path_str.is_empty() {
        None
    } else {
        Some(PathBuf::from(path_str))
    }
}

/// A command for a short background query. It gets a session of its own, since
/// terminals such as Terminal.app show every program on their tty in the title.
pub fn background_command(program: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid` is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                let _ = rustix::process::setsid();
                Ok(())
            });
        }
    }
    cmd
}

/// Query the live current working directory of a running process by PID.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        // A deleted folder is reported as "<path> (deleted)".
        std::fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()
            .filter(|dir| dir.is_dir())
    }
    #[cfg(target_os = "macos")]
    {
        let out = background_command("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        for line in stdout.lines() {
            if let Some(path) = line.strip_prefix('n')
                && !path.is_empty()
            {
                return Some(PathBuf::from(path));
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Whether this command line starts an interactive shell reading typed commands
/// (as opposed to `sh -c "..."` or another program).
pub fn is_interactive_shell(program: &str, args: &[String]) -> bool {
    const SHELLS: &[&str] = &[
        "sh", "bash", "zsh", "fish", "dash", "ash", "ksh", "mksh", "tcsh", "csh", "nu", "elvish",
        "xonsh",
    ];
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if name == "busybox" {
        return args
            .split_first()
            .is_some_and(|(applet, rest)| is_interactive_shell(applet, rest));
    }
    // Versioned binaries such as `bash-5.2`.
    let name = match name.split_once('-') {
        Some((base, version)) if version.starts_with(|c: char| c.is_ascii_digit()) => base,
        _ => name,
    };
    if !SHELLS.contains(&name) {
        return false;
    }
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        let takes_value = match name {
            "bash" => matches!(arg, "--rcfile" | "--init-file"),
            "fish" => matches!(
                arg,
                "-C" | "--init-command" | "-f" | "--features" | "-d" | "--debug" | "-o"
            ),
            "nu" => matches!(
                arg,
                "-e" | "--execute" | "--config" | "--env-config" | "-I" | "--include-path"
            ),
            "xonsh" => matches!(arg, "--rc" | "-D"),
            _ => false,
        } || (name != "fish" && matches!(arg, "-o" | "+o" | "-O" | "+O"));
        if takes_value {
            args.next();
        } else if arg.starts_with("--") {
            if arg == "--command" || arg.starts_with("--command=") || arg == "--commands" {
                return false;
            }
        } else if let Some(flags) = arg.strip_prefix('-') {
            // `-c`, also combined as in `-lc`, runs a one-off command.
            if flags.contains('c') {
                return false;
            }
        } else if !arg.starts_with('+') {
            return false; // a script
        }
    }
    true
}

/// Environment that keeps a shell's input out of the user's history file:
/// `fish_history` for fish, `HISTFILE` for bash/zsh/ksh.
pub const NO_HISTORY_ENV: [(&str, &str); 2] = [("fish_history", ""), ("HISTFILE", "")];

/// Everything needed to spawn a program inside a new PTY.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SpawnRequest {
    pub id: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Extra environment variables (on top of TERM/KONSOL defaults).
    pub env: Vec<(String, String)>,
    /// Environment variables to remove before spawning.
    pub remove_env: Vec<String>,
    pub rows: u16,
    pub cols: u16,
    pub scrollback: usize,
}

impl SpawnRequest {
    pub fn new(id: impl Into<String>, program: impl Into<String>, cwd: PathBuf) -> Self {
        Self {
            id: id.into(),
            program: program.into(),
            args: Vec::new(),
            cwd,
            env: Vec::new(),
            remove_env: vec![
                // Allow launching an agent from inside another instance of it.
                "CLAUDECODE".into(),
                "CLAUDE_CODE_ENTRYPOINT".into(),
                "CLAUDE_CODE_SSE_PORT".into(),
            ],
            rows: 40,
            cols: 120,
            scrollback: 5_000,
        }
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args = args.into_iter().map(Into::into).collect();
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn size(mut self, rows: u16, cols: u16) -> Self {
        self.rows = rows.max(1);
        self.cols = cols.max(1);
        self
    }
}

/// Point-in-time runtime information about a terminal's child process.
#[derive(Debug, Clone)]
pub struct TerminalRuntime {
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub last_output: Option<Instant>,
    pub bytes_read: u64,
    pub started: Instant,
}

impl TerminalRuntime {
    pub fn idle_ms(&self) -> u64 {
        self.last_output
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or_else(|| self.started.elapsed().as_millis() as u64)
    }
}

struct RuntimeState {
    alive: bool,
    exit_code: Option<i32>,
    last_output: Option<Instant>,
    bytes_read: u64,
}

/// What is on the other side of the terminal.
enum Link {
    Pty {
        master: Mutex<Box<dyn MasterPty + Send>>,
        killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    },
    /// The PTY belongs to a keeper process, see [`keeper`].
    #[cfg(unix)]
    Kept {
        name: String,
        stream: Arc<Mutex<std::os::unix::net::UnixStream>>,
    },
}

struct OpenedPty {
    master: Box<dyn MasterPty + Send>,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

/// Start the program of `req` in a new PTY.
fn open_pty(req: &SpawnRequest) -> Result<OpenedPty> {
    let rows = req.rows.max(1);
    let cols = req.cols.max(1);

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("failed to open a pseudo terminal")?;

    let mut cmd = CommandBuilder::new(&req.program);
    cmd.args(&req.args);
    if req.cwd.exists() {
        cmd.cwd(&req.cwd);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    cmd.env("KONSOL", "1");
    cmd.env("KONSOL_TERMINAL_ID", &req.id);
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    for key in &req.remove_env {
        cmd.env_remove(key);
    }

    let child = pair
        .slave
        .spawn_command(cmd)
        .with_context(|| format!("failed to spawn '{}'", req.program))?;
    // The slave side is no longer needed in the parent.
    drop(pair.slave);

    let reader = pair
        .master
        .try_clone_reader()
        .context("failed to clone PTY reader")?;
    let writer = pair
        .master
        .take_writer()
        .context("failed to take PTY writer")?;
    Ok(OpenedPty {
        master: pair.master,
        reader,
        writer,
        child,
    })
}

fn exit_of(waited: std::io::Result<portable_pty::ExitStatus>) -> (Option<i32>, bool) {
    match waited {
        Ok(status) if status.success() => (Some(0), true),
        Ok(status) => (status.exit_code().try_into().ok(), false),
        Err(_) => (None, false),
    }
}

/// Foreground process group of the terminal whose session leader is `pid`.
#[cfg(unix)]
fn foreground_group(pid: u32) -> Option<u32> {
    let text = if cfg!(target_os = "linux") {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name in parentheses may contain anything.
        let (_, rest) = stat.rsplit_once(')')?;
        rest.split_whitespace().nth(5)?.to_string()
    } else {
        let out = background_command("ps")
            .args(["-o", "tpgid=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    text.parse().ok()
}

struct TerminalInner {
    id: String,
    parser: Mutex<Parser<TerminalCallbacks>>,
    link: Link,
    writer: Mutex<Box<dyn Write + Send>>,
    interactive_shell: bool,
    /// Nothing was typed since the last Enter (or Ctrl+C/Ctrl+U).
    line_empty: AtomicBool,
    /// An `Output` event was sent and its receiver has not looked yet.
    output_announced: AtomicBool,
    size: Mutex<(u16, u16)>,
    runtime: Mutex<RuntimeState>,
    child_pid: Option<u32>,
    started: Instant,
}

/// End the process group of `pid`: ask first, then force. Blocks shortly.
#[cfg(unix)]
pub fn kill_process_group(pid: u32) {
    use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
    let Some(group) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
        return;
    };
    // The `kill` program is no help: some versions silently ignore groups.
    let _ = kill_process_group(group, Signal::HUP);
    let _ = kill_process_group(group, Signal::TERM);
    for _ in 0..25 {
        if test_kill_process_group(group).is_err() {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = kill_process_group(group, Signal::KILL);
}

impl TerminalInner {
    fn kill(&self) {
        #[cfg(unix)]
        if let Link::Kept { stream, .. } = &self.link {
            let stream = lock(stream);
            let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(200)));
            // The keeper ends the program, also after this process has ended.
            if keeper::write_frame(&*stream, b'K', b"").is_ok() || !lock(&self.runtime).alive {
                return;
            }
        }
        #[cfg(unix)]
        if let Some(pid) = self.child_pid {
            kill_process_group(pid);
        }
        if let Link::Pty { killer, .. } = &self.link {
            let _ = lock(killer).kill();
        }
    }

    fn ended(
        &self,
        events: &UnboundedSender<TerminalEvent>,
        exit_code: Option<i32>,
        success: bool,
    ) {
        {
            let mut rt = lock(&self.runtime);
            rt.alive = false;
            rt.exit_code = exit_code;
        }
        let _ = events.send(TerminalEvent::Exited {
            terminal_id: self.id.clone(),
            exit_code,
            success,
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Drop for TerminalInner {
    fn drop(&mut self) {
        // Kept programs only end when asked to: a panic also drops everything.
        if matches!(self.link, Link::Pty { .. }) {
            self.kill();
        }
        // Dropping the master fd hangs up the slave side on Unix; the reader
        // thread unblocks and exits.
    }
}

/// Input for a program that runs in a keeper.
#[cfg(unix)]
struct KeptWriter(Arc<Mutex<std::os::unix::net::UnixStream>>);

#[cfg(unix)]
impl Write for KeptWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let part = &data[..data.len().min(1024 * 1024)];
        keeper::write_frame(&*lock(&self.0), b'I', part)?;
        Ok(part.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Output of a program that runs in a keeper.
#[cfg(unix)]
struct KeptReader {
    stream: std::io::BufReader<std::os::unix::net::UnixStream>,
    rest: std::io::Cursor<Vec<u8>>,
    inner: Arc<TerminalInner>,
    events: UnboundedSender<TerminalEvent>,
    past: Arc<AtomicBool>,
}

#[cfg(unix)]
impl Read for KeptReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            let n = self.rest.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            match keeper::read_frame(&mut self.stream) {
                Ok((kind @ (b'O' | b'P'), data)) => {
                    self.past.store(kind == b'P', Ordering::Relaxed);
                    self.rest = std::io::Cursor::new(data);
                }
                Ok((b'X', data)) => {
                    let (code, success) = keeper::parse_exit(&data);
                    self.inner.ended(&self.events, code, success);
                }
                Ok(_) => {}
                Err(_) => {
                    // The keeper is gone, and the program with it.
                    if lock(&self.inner.runtime).alive {
                        self.inner.ended(&self.events, None, false);
                    }
                    return Ok(0);
                }
            }
        }
    }
}

/// Cloneable handle to a running terminal session.
#[derive(Clone)]
pub struct TerminalHandle {
    inner: Arc<TerminalInner>,
}

impl TerminalHandle {
    /// Spawn `req.program` inside a new PTY and start pumping its output.
    pub fn spawn(req: SpawnRequest, events: UnboundedSender<TerminalEvent>) -> Result<Self> {
        let pty = open_pty(&req)?;
        let child_pid = pty.child.process_id();
        let link = Link::Pty {
            killer: Mutex::new(pty.child.clone_killer()),
            master: Mutex::new(pty.master),
        };
        let inner = Self::inner(
            &req.id,
            (req.rows, req.cols),
            req.scrollback,
            link,
            pty.writer,
            is_interactive_shell(&req.program, &req.args),
            child_pid,
            &events,
        );
        Self::pump(pty.reader, Arc::clone(&inner), events.clone())?;

        // Waiter thread: reap the child and notify the app loop.
        let mut child = pty.child;
        let waiter = Arc::clone(&inner);
        thread::Builder::new()
            .name(format!("konsol-waiter-{}", req.id))
            .spawn(move || {
                let (exit_code, success) = exit_of(child.wait());
                waiter.ended(&events, exit_code, success);
            })
            .context("failed to spawn terminal waiter thread")?;
        Ok(Self { inner })
    }

    /// Like [`Self::spawn`], but the program survives the end of this process
    /// unless it is ended with [`Self::kill`]. `name` must be unique; `meta` is
    /// given back by [`Self::attach`].
    #[cfg(unix)]
    pub fn spawn_kept(
        keeper: &keeper::Keeper,
        name: &str,
        req: SpawnRequest,
        meta: serde_json::Value,
        events: UnboundedSender<TerminalEvent>,
    ) -> Result<Self> {
        let scrollback = req.scrollback;
        let (stream, welcome) = keeper.start(req, name, meta)?;
        Self::from_keeper(name, stream, &welcome, scrollback, events)
    }

    /// Take over a program that survived the Konsol that started it.
    #[cfg(unix)]
    pub fn attach(
        keeper: &keeper::Keeper,
        name: &str,
        scrollback: usize,
        events: UnboundedSender<TerminalEvent>,
    ) -> Result<(Self, serde_json::Value)> {
        let (stream, welcome) = keeper.connect(name)?;
        let handle = Self::from_keeper(name, stream, &welcome, scrollback, events)?;
        Ok((handle, welcome.meta))
    }

    #[cfg(unix)]
    fn from_keeper(
        name: &str,
        stream: std::os::unix::net::UnixStream,
        welcome: &keeper::Welcome,
        scrollback: usize,
        events: UnboundedSender<TerminalEvent>,
    ) -> Result<Self> {
        let reader = std::io::BufReader::with_capacity(32 * 1024, stream.try_clone()?);
        let stream = Arc::new(Mutex::new(stream));
        let inner = Self::inner(
            &welcome.id,
            (welcome.rows, welcome.cols),
            scrollback,
            Link::Kept {
                name: name.to_string(),
                stream: Arc::clone(&stream),
            },
            Box::new(KeptWriter(stream)),
            welcome.interactive_shell,
            welcome.pid,
            &events,
        );
        let past = Arc::clone(&lock(&inner.parser).callbacks().past);
        let reader = KeptReader {
            stream: reader,
            rest: Default::default(),
            inner: Arc::clone(&inner),
            events: events.clone(),
            past,
        };
        Self::pump(Box::new(reader), Arc::clone(&inner), events)?;
        Ok(Self { inner })
    }

    /// Name for [`Self::attach`], if this terminal survives a crash.
    pub fn kept_name(&self) -> Option<&str> {
        match &self.inner.link {
            Link::Pty { .. } => None,
            #[cfg(unix)]
            Link::Kept { name, .. } => Some(name),
        }
    }

    /// Lose the connection to the keeper as in a crash. For tests.
    #[doc(hidden)]
    pub fn disconnect(&self) {
        #[cfg(unix)]
        if let Link::Kept { stream, .. } = &self.inner.link {
            let _ = lock(stream).shutdown(std::net::Shutdown::Both);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn inner(
        id: &str,
        (rows, cols): (u16, u16),
        scrollback: usize,
        link: Link,
        writer: Box<dyn Write + Send>,
        interactive_shell: bool,
        child_pid: Option<u32>,
        events: &UnboundedSender<TerminalEvent>,
    ) -> Arc<TerminalInner> {
        let non_zero = |n| NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN);
        let (rows, cols) = (non_zero(rows), non_zero(cols));
        Arc::new(TerminalInner {
            id: id.to_string(),
            parser: Mutex::new(Parser::new_with_callbacks(
                rows,
                cols,
                scrollback,
                TerminalCallbacks::new(id.to_string(), events.clone()),
            )),
            link,
            writer: Mutex::new(writer),
            interactive_shell,
            line_empty: AtomicBool::new(true),
            output_announced: AtomicBool::new(false),
            size: Mutex::new((rows.get(), cols.get())),
            runtime: Mutex::new(RuntimeState {
                alive: true,
                exit_code: None,
                last_output: None,
                bytes_read: 0,
            }),
            child_pid,
            started: Instant::now(),
        })
    }

    fn pump(
        reader: Box<dyn Read + Send>,
        inner: Arc<TerminalInner>,
        events: UnboundedSender<TerminalEvent>,
    ) -> Result<()> {
        // Reader thread: pump PTY output into the emulator, coalescing
        // Synchronized Output (CSI ? 2026 h ... CSI ? 2026 l) frames even when
        // markers are split across read() chunks, and answering terminal queries.
        {
            const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
            const SYNC_END: &[u8] = b"\x1b[?2026l";
            const MAX_SYNC_BYTES: usize = 256 * 1024;

            fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
                haystack.windows(needle.len()).position(|w| w == needle)
            }

            /// Length of the longest suffix of `data` that is a strict prefix of `marker`.
            fn trailing_prefix_len(data: &[u8], marker: &[u8]) -> usize {
                let max = data.len().min(marker.len().saturating_sub(1));
                for k in (1..=max).rev() {
                    if data[data.len() - k..] == marker[..k] {
                        return k;
                    }
                }
                0
            }

            thread::Builder::new()
                .name(format!("konsol-reader-{}", inner.id))
                .spawn(move || {
                    let mut reader = reader;
                    let mut buf = [0u8; 16 * 1024];
                    let mut in_sync = false;
                    let mut sync_buf: Vec<u8> = Vec::new();
                    let mut carry: Vec<u8> = Vec::new();

                    let flush = |data: &[u8],
                                 inner: &Arc<TerminalInner>,
                                 events: &UnboundedSender<TerminalEvent>|
                     -> bool {
                        if data.is_empty() {
                            return true;
                        }
                        let replies = {
                            let mut parser = inner
                                .parser
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            parser.process(data);
                            parser.callbacks_mut().take_replies()
                        };
                        if !replies.is_empty()
                            && let Ok(mut writer) = inner.writer.lock()
                        {
                            for reply in replies {
                                let _ = writer.write_all(&reply);
                            }
                            let _ = writer.flush();
                        }
                        {
                            let mut rt = inner
                                .runtime
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            rt.last_output = Some(Instant::now());
                            rt.bytes_read += data.len() as u64;
                        }
                        // The screen was updated above, so whoever still has to
                        // look at it because of the last event sees this too.
                        if inner.output_announced.swap(true, Ordering::SeqCst) {
                            return !events.is_closed();
                        }
                        events
                            .send(TerminalEvent::Output {
                                terminal_id: inner.id.clone(),
                            })
                            .is_ok()
                    };

                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) | Err(_) => {
                                if !carry.is_empty() {
                                    let _ = flush(&carry, &inner, &events);
                                }
                                if !sync_buf.is_empty() {
                                    let _ = flush(&sync_buf, &inner, &events);
                                }
                                break;
                            }
                            Ok(n) => {
                                let chunk_owned: Vec<u8>;
                                let mut slice: &[u8] = if carry.is_empty() {
                                    &buf[..n]
                                } else {
                                    let mut merged = std::mem::take(&mut carry);
                                    merged.extend_from_slice(&buf[..n]);
                                    chunk_owned = merged;
                                    &chunk_owned
                                };
                                while !slice.is_empty() {
                                    if !in_sync {
                                        if let Some(pos) = find_subslice(slice, SYNC_BEGIN) {
                                            if !flush(&slice[..pos], &inner, &events) {
                                                return;
                                            }
                                            in_sync = true;
                                            sync_buf.clear();
                                            slice = &slice[pos + SYNC_BEGIN.len()..];
                                        } else {
                                            let tail = trailing_prefix_len(slice, SYNC_BEGIN);
                                            let ready = slice.len() - tail;
                                            if ready > 0 && !flush(&slice[..ready], &inner, &events)
                                            {
                                                return;
                                            }
                                            if tail > 0 {
                                                carry.extend_from_slice(&slice[ready..]);
                                            }
                                            break;
                                        }
                                    } else {
                                        let prev_len = sync_buf.len();
                                        sync_buf.extend_from_slice(slice);
                                        let search_from = prev_len
                                            .saturating_sub(SYNC_END.len().saturating_sub(1));
                                        if let Some(rel) =
                                            find_subslice(&sync_buf[search_from..], SYNC_END)
                                        {
                                            let end_pos = search_from + rel;
                                            let remainder =
                                                sync_buf[end_pos + SYNC_END.len()..].to_vec();
                                            let frame_bytes = sync_buf[..end_pos].to_vec();
                                            sync_buf.clear();
                                            in_sync = false;
                                            if !flush(&frame_bytes, &inner, &events) {
                                                return;
                                            }
                                            if remainder.is_empty() {
                                                break;
                                            }
                                            // Process any trailing bytes after SYNC_END
                                            let mut rem_slice: &[u8] = &remainder;
                                            while !rem_slice.is_empty() {
                                                if let Some(pos) =
                                                    find_subslice(rem_slice, SYNC_BEGIN)
                                                {
                                                    if !flush(&rem_slice[..pos], &inner, &events) {
                                                        return;
                                                    }
                                                    in_sync = true;
                                                    rem_slice =
                                                        &rem_slice[pos + SYNC_BEGIN.len()..];
                                                    if let Some(epos) =
                                                        find_subslice(rem_slice, SYNC_END)
                                                    {
                                                        in_sync = false;
                                                        if !flush(
                                                            &rem_slice[..epos],
                                                            &inner,
                                                            &events,
                                                        ) {
                                                            return;
                                                        }
                                                        rem_slice =
                                                            &rem_slice[epos + SYNC_END.len()..];
                                                    } else {
                                                        sync_buf.extend_from_slice(rem_slice);
                                                        break;
                                                    }
                                                } else {
                                                    let tail =
                                                        trailing_prefix_len(rem_slice, SYNC_BEGIN);
                                                    let ready = rem_slice.len() - tail;
                                                    if ready > 0
                                                        && !flush(
                                                            &rem_slice[..ready],
                                                            &inner,
                                                            &events,
                                                        )
                                                    {
                                                        return;
                                                    }
                                                    if tail > 0 {
                                                        carry
                                                            .extend_from_slice(&rem_slice[ready..]);
                                                    }
                                                    break;
                                                }
                                            }
                                            break;
                                        } else {
                                            if sync_buf.len() >= MAX_SYNC_BYTES {
                                                in_sync = false;
                                                if !flush(&sync_buf, &inner, &events) {
                                                    return;
                                                }
                                                sync_buf.clear();
                                            }
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                })
                .context("failed to spawn terminal reader thread")?;
        }
        Ok(())
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    /// Write raw bytes to the child's stdin.
    pub fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut writer = self
            .inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        writer.write_all(bytes)?;
        // Focus reports are not typed text.
        if let Some(last) = bytes.last()
            && !matches!(bytes, b"\x1b[I" | b"\x1b[O")
        {
            let empty = matches!(last, b'\r' | b'\n' | 0x03 | 0x15);
            self.inner.line_empty.store(empty, Ordering::Relaxed);
        }
        writer.flush()
    }

    /// True while an interactive shell itself (not a program started from it)
    /// is in the foreground, so submitted text would run as a command.
    pub fn at_shell_prompt(&self) -> bool {
        if !self.inner.interactive_shell || !self.is_alive() {
            return false;
        }
        self.foreground_program().is_none()
    }

    /// Process group in the foreground if it is not the terminal's first
    /// program, which is how a shell runs what it was told to.
    pub fn foreground_program(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            let pid = self.inner.child_pid?;
            let group = match &self.inner.link {
                Link::Pty { master, .. } => lock(master)
                    .process_group_leader()
                    .and_then(|leader| u32::try_from(leader).ok()),
                Link::Kept { .. } => foreground_group(pid),
            };
            group.filter(|group| *group != pid)
        }
        #[cfg(not(unix))]
        None
    }

    /// Submit `text`; at a shell prompt it is prefixed with a space, which fish
    /// (and bash/zsh with ignore-space) take as "do not save to history".
    pub fn submit_text(&self, text: &str) -> std::io::Result<()> {
        let fresh_command = !text.is_empty()
            && !text.starts_with(char::is_whitespace)
            && self.inner.line_empty.load(Ordering::Relaxed)
            && self.at_shell_prompt()
            && !self.with_screen(|s| {
                // Continuation prompt: a space would change a heredoc or string.
                let (row, col) = s.cursor_position();
                let line = s.contents_between(row, 0, row, col);
                let line = line.trim();
                line == ">" || line.ends_with("heredoc>") || line.ends_with("quote>")
            });
        if fresh_command {
            self.write_text(&format!(" {text}"), true)
        } else {
            self.write_text(text, true)
        }
    }

    /// Whether the running program wants to know about the mouse.
    pub fn takes_mouse(&self) -> bool {
        self.with_screen(|s| s.mouse_protocol_mode() != vt100::MouseProtocolMode::None)
    }

    /// Whether the running program wants to know what was pasted.
    pub fn takes_pastes(&self) -> bool {
        self.with_screen(|s| s.bracketed_paste())
    }

    /// Enter what the user pasted. Unlike with [`Self::write_text`] a program
    /// that can tell pasted from typed text always learns that it was pasted.
    pub fn paste(&self, text: &str) -> std::io::Result<()> {
        if !self.takes_pastes() {
            return self.write_text(text, false);
        }
        let mut plain = text.replace("\r\n", "\r").replace('\n', "\r");
        // The text must not be able to end the paste early.
        plain.retain(|c| !c.is_control() || matches!(c, '\r' | '\t'));
        self.write(format!("\x1b[200~{plain}\x1b[201~").as_bytes())
    }

    /// Type text, handling multi-line input via bracketed paste when the
    /// running program enabled it, then optionally press Enter.
    pub fn write_text(&self, text: &str, submit: bool) -> std::io::Result<()> {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut payload: Vec<u8> = if normalized.contains('\n') {
            let bracketed = self.with_screen(|s| s.bracketed_paste());
            if bracketed {
                let mut out = Vec::with_capacity(normalized.len() + 16);
                out.extend_from_slice(b"\x1b[200~");
                // The text must not be able to end the paste early.
                let mut plain = normalized.replace('\n', "\r");
                plain.retain(|c| !c.is_control() || matches!(c, '\r' | '\t'));
                out.extend_from_slice(plain.as_bytes());
                out.extend_from_slice(b"\x1b[201~");
                out
            } else {
                normalized.replace('\n', " ").into_bytes()
            }
        } else {
            normalized.into_bytes()
        };
        if submit {
            payload.push(b'\r');
        }
        self.write(&payload)
    }

    /// Send a named key or key combination such as `ctrl-c`, `enter`, `up`.
    pub fn send_key(&self, key: &str) -> Result<(), String> {
        let bytes = encode::named_key(key)?;
        self.write(&bytes).map_err(|e| e.to_string())
    }

    /// Send Ctrl+C to the foreground process.
    pub fn interrupt(&self) {
        let _ = self.write(b"\x03");
    }

    /// Resize both the kernel PTY and the emulator.
    pub fn resize(&self, rows: u16, cols: u16) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let mut size = self
            .inner
            .size
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *size == (rows, cols) {
            return;
        }
        *size = (rows, cols);
        match &self.inner.link {
            Link::Pty { master, .. } => {
                let _ = lock(master).resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                });
            }
            #[cfg(unix)]
            Link::Kept { stream, .. } => {
                let [a, b] = rows.to_le_bytes();
                let [c, d] = cols.to_le_bytes();
                let _ = keeper::write_frame(&*lock(stream), b'R', &[a, b, c, d]);
            }
        }
        {
            let mut parser = self
                .inner
                .parser
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let (Some(r), Some(c)) = (NonZeroU16::new(rows), NonZeroU16::new(cols)) {
                parser.set_size(r, c);
            }
        }
    }

    /// Latest terminal title set via OSC 0 or OSC 2 (if any).
    pub fn title(&self) -> Option<String> {
        let parser = self
            .inner
            .parser
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        parser.callbacks().title.clone()
    }

    /// Forward a mouse event if the running child process enabled VT mouse
    /// reporting. Returns `true` when the event was consumed by the child.
    pub fn send_mouse(
        &self,
        kind: MouseEventKind,
        modifiers: KeyModifiers,
        col: u16,
        row: u16,
    ) -> bool {
        let (mode, encoding) =
            self.with_screen(|s| (s.mouse_protocol_mode(), s.mouse_protocol_encoding()));
        if mode == MouseProtocolMode::None {
            return false;
        }
        let bytes = encode::encode_mouse(kind, modifiers, col, row, mode, encoding);
        if !bytes.is_empty() {
            let _ = self.write(&bytes);
        }
        true
    }

    /// Access the emulated screen (for rendering or inspection).
    pub fn with_screen<R>(&self, f: impl FnOnce(&Screen) -> R) -> R {
        let parser = self
            .inner
            .parser
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(parser.screen())
    }

    /// Scroll the view into history (0 = live viewport).
    pub fn set_scrollback(&self, rows: usize) {
        let mut parser = self
            .inner
            .parser
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        parser.screen_mut().set_scrollback(rows);
    }

    pub fn scrollback(&self) -> usize {
        self.with_screen(|s| s.scrollback())
    }

    pub fn scrollback_len(&self) -> usize {
        self.with_screen(|s| s.scrollback_len())
    }

    /// Every row of the history and the screen, oldest first, each with
    /// whether its text goes on in the next row.
    pub fn history_rows(&self) -> Vec<(String, bool)> {
        let mut parser = lock(&self.inner.parser);
        let (height, width) = parser.screen().size();
        let (height, width) = (usize::from(height.get()), width.get());
        let saved = parser.screen().scrollback();
        let mut above = parser.screen().scrollback_len();
        let mut rows = Vec::with_capacity(above + height);
        loop {
            let screen = parser.screen_mut();
            screen.set_scrollback(above);
            // The last page also has the rows of the screen itself.
            let take = if above == 0 {
                height
            } else {
                above.min(height)
            };
            let texts = screen.rows(0, width).take(take);
            rows.extend(
                texts
                    .enumerate()
                    .map(|(y, text)| (text, screen.row_wrapped(y as u16))),
            );
            if above == 0 {
                break;
            }
            above -= take;
        }
        parser.screen_mut().set_scrollback(saved);
        rows
    }

    /// For each visible row, whether its text goes on in the next one.
    pub fn wrapped_rows(&self) -> Vec<bool> {
        self.with_screen(|s| (0..s.size().0.get()).map(|y| s.row_wrapped(y)).collect())
    }

    /// Plain-text snapshot of the screen; optionally includes scrollback and
    /// is limited to the last `max_lines` non-empty lines.
    pub fn screen_text(&self, include_scrollback: bool, max_lines: usize) -> String {
        let content = if include_scrollback {
            let mut text = String::new();
            for (row, wrapped) in self.history_rows() {
                text.push_str(&row);
                if !wrapped {
                    text.push('\n');
                }
            }
            text
        } else {
            self.with_screen(|screen| screen.contents())
        };
        let mut lines: Vec<String> = content
            .lines()
            .map(|line| line.trim_end().to_string())
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        if lines.len() > max_lines {
            lines = lines.split_off(lines.len() - max_lines);
        }
        lines.join("\n")
    }

    /// Ask for an [`TerminalEvent::Output`] event for output from now on. Call
    /// this before reading the screen, never after, or output can be missed.
    pub fn expect_output(&self) {
        self.inner.output_announced.store(false, Ordering::SeqCst);
    }

    /// Runtime status of the child process.
    pub fn runtime(&self) -> TerminalRuntime {
        let rt = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        TerminalRuntime {
            alive: rt.alive,
            exit_code: rt.exit_code,
            last_output: rt.last_output,
            bytes_read: rt.bytes_read,
            started: self.inner.started,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.runtime().alive
    }

    /// OS process id of the PTY's child process (and its Unix process group).
    pub fn pid(&self) -> Option<u32> {
        self.inner.child_pid
    }

    /// Best-effort live working directory of the PTY's child shell process.
    pub fn current_cwd(&self) -> Option<PathBuf> {
        self.inner.child_pid.and_then(process_cwd)
    }

    /// Terminate the child process and its entire PTY process group (shells,
    /// agents, and any subprocesses they spawned).
    pub fn kill(&self) {
        self.inner.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc::unbounded_channel;

    fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if check() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn spawns_and_reads_output() {
        let (tx, _rx) = unbounded_channel();
        let req = SpawnRequest::new("term-test-1", "/bin/sh", std::env::temp_dir())
            .args(["-c", "printf 'hello from pty\\n'"]);
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        assert!(wait_until(Duration::from_secs(5), || {
            handle.screen_text(false, 50).contains("hello from pty")
        }));
        assert!(wait_until(Duration::from_secs(5), || !handle.is_alive()));
    }

    #[test]
    fn announcing_output_once_never_hides_the_last_change() {
        for round in 0..8 {
            let (tx, mut rx) = unbounded_channel();
            let script = "i=0; while [ $i -lt 3000 ]; do i=$((i+1)); echo row-$i; done; \
                          sleep 0.05; printf last-one; sleep 1";
            let req = SpawnRequest::new("term-once", "/bin/sh", std::env::temp_dir())
                .args(["-c", script]);
            let handle = TerminalHandle::spawn(req, tx).expect("spawn");
            // A viewer that only looks at the screen when told to.
            let (mut seen, mut events) = (String::new(), 0);
            let shown = wait_until(Duration::from_secs(5), || {
                while let Ok(event) = rx.try_recv() {
                    if matches!(event, TerminalEvent::Output { .. }) {
                        events += 1;
                        handle.expect_output();
                        seen = handle.screen_text(false, 50);
                    }
                }
                seen.contains("last-one")
            });
            assert!(shown, "round {round}: stale screen:\n{seen}");
            assert!(
                events < 1500,
                "round {round}: {events} events for 3000 writes"
            );
            handle.kill();
        }
    }

    #[test]
    fn sends_text_and_keys_to_shell() {
        let (tx, _rx) = unbounded_channel();
        let req = SpawnRequest::new("term-test-2", "/bin/sh", std::env::temp_dir()).size(20, 80);
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        // Wait for the shell to start.
        thread::sleep(Duration::from_millis(250));
        handle.write_text("echo konsol-$((1+1))", true).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            handle.screen_text(false, 50).contains("konsol-2")
        }));
        // Ctrl+C should keep the shell alive.
        handle.interrupt();
        handle.send_key("enter").unwrap();
        assert!(handle.is_alive());
        handle.kill();
    }

    #[test]
    fn resizes_screen() {
        let (tx, _rx) = unbounded_channel();
        let req = SpawnRequest::new("term-test-3", "/bin/sh", std::env::temp_dir());
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        handle.resize(10, 30);
        handle.with_screen(|s| {
            assert_eq!(
                s.size(),
                (NonZeroU16::new(10).unwrap(), NonZeroU16::new(30).unwrap())
            )
        });
        handle.kill();
    }

    #[test]
    fn named_keys_encode_common_sequences() {
        assert_eq!(encode::named_key("enter").unwrap(), b"\r");
        assert_eq!(encode::named_key("ctrl-c").unwrap(), vec![3]);
        assert_eq!(encode::named_key("up").unwrap(), b"\x1b[A");
        assert!(encode::named_key("nope").is_err());
    }

    #[test]
    fn osc_title_and_split_sync_output_work_reliably() {
        let (tx, mut rx) = unbounded_channel();
        let req = SpawnRequest::new("term-test-4", "/bin/sh", std::env::temp_dir()).args([
            "-c",
            "printf '\\033]0;Claude Code - demo\\007'; printf '\\033[?2026hSYNC_OK'; sleep 0.05; printf '\\033[?2026l\\n'",
        ]);
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        assert!(wait_until(Duration::from_secs(5), || {
            handle.screen_text(false, 20).contains("SYNC_OK")
        }));
        assert_eq!(handle.title().as_deref(), Some("Claude Code - demo"));
        let mut saw_title_event = false;
        while let Ok(ev) = rx.try_recv() {
            if let TerminalEvent::TitleChanged { title, .. } = ev
                && title == "Claude Code - demo"
            {
                saw_title_event = true;
            }
        }
        assert!(saw_title_event, "expected TerminalEvent::TitleChanged");
        handle.kill();
    }

    #[test]
    fn osc52_clipboard_copy_emits_decoded_event() {
        let (tx, mut rx) = unbounded_channel();
        // "hello konsol" -> base64 "aGVsbG8ga29uc29s"
        let req = SpawnRequest::new("term-test-5", "/bin/sh", std::env::temp_dir())
            .args(["-c", "printf '\\033]52;c;aGVsbG8ga29uc29s\\007DONE\\n'"]);
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        assert!(wait_until(Duration::from_secs(5), || {
            handle.screen_text(false, 20).contains("DONE")
        }));
        let mut copied: Option<String> = None;
        while let Ok(ev) = rx.try_recv() {
            if let TerminalEvent::ClipboardCopy { text, .. } = ev {
                copied = Some(text);
            }
        }
        assert_eq!(copied.as_deref(), Some("hello konsol"));
        handle.kill();
    }

    #[test]
    fn osc7_cwd_change_emits_decoded_path() {
        let (tx, mut rx) = unbounded_channel();
        let req = SpawnRequest::new("term-test-6", "/bin/sh", std::env::temp_dir()).args([
            "-c",
            "printf '\\033]7;file://localhost/tmp/my%%20project\\007CWD_OK\\n'",
        ]);
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        assert!(wait_until(Duration::from_secs(5), || {
            handle.screen_text(false, 20).contains("CWD_OK")
        }));
        let mut saw_cwd: Option<PathBuf> = None;
        while let Ok(ev) = rx.try_recv() {
            if let TerminalEvent::CwdChanged { cwd, .. } = ev {
                saw_cwd = Some(cwd);
            }
        }
        assert_eq!(saw_cwd, Some(PathBuf::from("/tmp/my project")));
        handle.kill();
    }

    #[test]
    fn interactive_shell_detection() {
        let shell = |p: &str, a: &[&str]| {
            is_interactive_shell(p, &a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(shell("/usr/bin/fish", &[]));
        assert!(shell("bash", &["-l"]));
        assert!(shell("bash", &["--norc", "-i"]));
        assert!(!shell("/bin/sh", &["-c", "sleep 1"]));
        assert!(!shell("bash", &["-lc", "sleep 1"]));
        assert!(!shell("bash", &["script.sh"]));
        assert!(!shell("claude", &[]));
        assert!(shell("bash", &["--rcfile", "/tmp/rc", "-O", "extglob"]));
        assert!(shell("fish", &["-C", "set x 1"]));
        assert!(shell("zsh", &["-o", "extendedglob"]));
        assert!(shell("/usr/bin/bash-5.2", &[]));
        assert!(shell("busybox", &["sh"]));
        assert!(!shell("busybox", &["ls"]));
        assert!(!shell("bash", &["--rcfile", "/tmp/rc", "-c", "true"]));
        assert!(!shell("fish", &["--command=true"]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn submitted_commands_stay_out_of_shell_history() {
        if !std::path::Path::new("/bin/bash").exists() {
            return;
        }
        let wait = |h: TerminalHandle, needle: &'static str| async move {
            for _ in 0..200 {
                if h.screen_text(true, 200).contains(needle) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            panic!("{needle} missing:\n{}", h.screen_text(true, 200));
        };
        let tmp = tempfile::tempdir().unwrap();
        for (name, private) in [("user", false), ("task", true)] {
            let hist = tmp.path().join(name);
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let mut req = SpawnRequest::new(name, "/bin/bash", tmp.path().to_path_buf())
                .args(["--norc", "--noprofile"])
                .env("HOME", tmp.path().to_string_lossy())
                .env("PS1", "READY$ ")
                .env("HISTCONTROL", "ignorespace")
                .env("HISTFILE", hist.to_string_lossy());
            if private {
                req.env
                    .extend(NO_HISTORY_ENV.map(|(k, v)| (k.to_string(), v.to_string())));
            }
            let h = TerminalHandle::spawn(req, tx).unwrap();
            wait(h.clone(), "READY$").await;
            assert!(h.at_shell_prompt());

            h.write_text("echo typed-$((40+2))", true).unwrap();
            wait(h.clone(), "typed-42").await;
            h.submit_text("echo agent-$((50+3))").unwrap();
            wait(h.clone(), "agent-53").await;
            // Finishing a partly typed word must not split it.
            h.write_text("echo par", false).unwrap();
            h.submit_text("tial-$((60+4))").unwrap();
            wait(h.clone(), "partial-64").await;
            // Another program in the foreground gets the text unchanged.
            h.submit_text("cat -vet").unwrap();
            for _ in 0..200 {
                if !h.at_shell_prompt() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            assert!(!h.at_shell_prompt());
            h.submit_text("x = 1").unwrap();
            wait(h.clone(), "\nx = 1$").await;
            h.write(b"\x04").unwrap();
            for _ in 0..200 {
                if h.at_shell_prompt() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            h.write_text("exit", true).unwrap();
            for _ in 0..200 {
                if !h.is_alive() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            let saved = std::fs::read_to_string(&hist).unwrap_or_default();
            if private {
                assert!(saved.is_empty(), "{saved}");
            } else {
                assert!(saved.contains("echo typed-"), "{saved}");
                assert!(!saved.contains("echo agent-"), "{saved}");
            }
        }
    }

    #[test]
    fn history_rows_are_complete_and_keep_the_view() {
        let (tx, _rx) = unbounded_channel();
        let script =
            "i=0; while [ $i -lt 95 ]; do i=$((i+1)); echo line-$i; done; printf '%030d' 7";
        let req = SpawnRequest::new("term-h", "/bin/sh", std::env::temp_dir())
            .args(["-c", script])
            .size(10, 20);
        let handle = TerminalHandle::spawn(req, tx).expect("spawn");
        assert!(wait_until(Duration::from_secs(5), || !handle.is_alive()
            && handle.screen_text(false, 50).ends_with('7')));
        handle.set_scrollback(13);
        let rows = handle.history_rows();
        assert_eq!(handle.scrollback(), 13);
        assert_eq!(rows.len(), handle.scrollback_len() + 10);
        for (i, (text, wrapped)) in rows.iter().take(95).enumerate() {
            assert_eq!(
                (text.as_str(), *wrapped),
                (format!("line-{}", i + 1).as_str(), false)
            );
        }
        assert_eq!(rows[95], ("0".repeat(20), true));
        assert_eq!(rows[96], (format!("{}7", "0".repeat(9)), false));
        let end = format!("line-94\nline-95\n{}7", "0".repeat(29));
        assert_eq!(handle.screen_text(true, 3), end);
    }
}
