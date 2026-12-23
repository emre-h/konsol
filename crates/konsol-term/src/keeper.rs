//! Terminals that outlive Konsol.
//!
//! A keeper is a small process that owns one PTY and passes bytes between it
//! and Konsol over a Unix socket. When Konsol disappears without asking for the
//! end (crash, closed window, lost SSH connection), the keeper keeps the
//! program running, remembers its output and waits for the next Konsol.
//!
//! Frames are `[kind: u8][length: u32 LE][payload]`.
//! To the keeper: `S` start, `A` attach, `I` input, `R` resize, `K` end.
//! From the keeper: `W` welcome, `P` output of the past, `O` output, `X` exit.

use std::io::{self, Read, Write};
use std::num::NonZeroU16;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use portable_pty::{MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{SpawnRequest, is_interactive_shell, kill_process_group, open_pty};

/// Changes when an older keeper could not talk to a newer Konsol.
const VERSION: u32 = 1;
/// Raw output remembered for the next Konsol (up to twice as much between
/// clean-ups). Older output only leaves its effect on the screen.
const REMEMBERED: usize = 1024 * 1024;
/// A program that nobody came back for is ended after this time.
const ABANDONED: Duration = Duration::from_secs(24 * 3600);
const MAX_FRAME: usize = 16 * 1024 * 1024;
/// `sun_path` has 104 bytes on macOS and 108 on Linux.
const MAX_SOCKET_PATH: usize = 100;

/// How to start keepers.
#[derive(Debug, Clone)]
pub struct Keeper {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Private directory of the sockets.
    pub dir: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Start {
    request: SpawnRequest,
    socket: PathBuf,
    meta: Value,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Welcome {
    version: u32,
    pub id: String,
    pub pid: Option<u32>,
    pub rows: u16,
    pub cols: u16,
    pub interactive_shell: bool,
    /// Given at the start and returned unchanged to the next Konsol.
    pub meta: Value,
    error: Option<String>,
}

pub(crate) fn write_frame(mut to: impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    to.write_all(&frame)
}

pub(crate) fn read_frame(mut from: impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    from.read_exact(&mut head)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut payload = vec![0; len];
    from.read_exact(&mut payload)?;
    Ok((head[0], payload))
}

pub(crate) fn exit_payload(code: Option<i32>, success: bool) -> Vec<u8> {
    let mut out = vec![u8::from(success), u8::from(code.is_some())];
    out.extend_from_slice(&code.unwrap_or(0).to_le_bytes());
    out
}

pub(crate) fn parse_exit(payload: &[u8]) -> (Option<i32>, bool) {
    match *payload {
        [success, known, a, b, c, d] => (
            (known == 1).then(|| i32::from_le_bytes([a, b, c, d])),
            success == 1,
        ),
        _ => (None, false),
    }
}

/// Whether starting failed because of the program itself, so that starting it
/// without a keeper would fail as well.
#[derive(Debug)]
pub struct ProgramFailed(String);

impl std::fmt::Display for ProgramFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProgramFailed {}

/// macOS refuses this once the other side hung up. That is no reason to stop:
/// what was sent can still be read, and after it reading ends by itself.
fn wait_at_most(stream: &UnixStream, time: Option<Duration>) {
    let _ = stream.set_read_timeout(time);
}

fn receive_welcome(stream: &UnixStream, wait: Duration) -> Result<Welcome> {
    wait_at_most(stream, Some(wait));
    let (kind, payload) = read_frame(stream).context("the terminal keeper does not answer")?;
    wait_at_most(stream, None);
    if kind != b'W' {
        bail!("unexpected answer from the terminal keeper");
    }
    let welcome: Welcome = serde_json::from_slice(&payload)?;
    if let Some(error) = welcome.error {
        return Err(ProgramFailed(error).into());
    }
    if welcome.version != VERSION {
        bail!("the terminal belongs to another version of Konsol");
    }
    Ok(welcome)
}

impl Keeper {
    /// Start a keeper process for `request`.
    pub(crate) fn start(
        &self,
        request: SpawnRequest,
        name: &str,
        meta: Value,
    ) -> Result<(UnixStream, Welcome)> {
        let (ours, theirs) = UnixStream::pair()?;
        let mut child = std::process::Command::new(&self.program)
            .args(&self.args)
            .stdin(std::os::fd::OwnedFd::from(theirs))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            // Do not keep the folder where Konsol was started in use.
            .current_dir("/")
            .spawn()
            .context("cannot start the terminal keeper")?;
        // Only to not leave a zombie behind.
        thread::Builder::new()
            .name("konsol-keeper-wait".into())
            .stack_size(64 * 1024)
            .spawn(move || child.wait())?;
        let welcome = self.request_start(&ours, request, name, meta)?;
        Ok((ours, welcome))
    }

    pub(crate) fn request_start(
        &self,
        stream: &UnixStream,
        request: SpawnRequest,
        name: &str,
        meta: Value,
    ) -> Result<Welcome> {
        let socket = self.dir.join(format!("{name}.sock"));
        if socket.as_os_str().len() > MAX_SOCKET_PATH {
            bail!("the path {} is too long for a socket", socket.display());
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        // Whoever can connect controls the terminal.
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        let start = Start {
            request,
            socket,
            meta,
        };
        write_frame(stream, b'S', &serde_json::to_vec(&start)?)?;
        receive_welcome(stream, Duration::from_secs(10))
    }

    /// Names of the terminals that may still run, oldest first.
    pub fn kept(&self) -> Vec<String> {
        let mut found: Vec<_> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let name = name.strip_suffix(".sock")?.to_string();
                Some((entry.metadata().ok()?.modified().ok()?, name))
            })
            .collect();
        found.sort();
        found.into_iter().map(|(_, name)| name).collect()
    }

    pub(crate) fn connect(&self, name: &str) -> Result<(UnixStream, Welcome)> {
        let socket = self.dir.join(format!("{name}.sock"));
        let stream = match UnixStream::connect(&socket) {
            Ok(stream) => stream,
            Err(err) => {
                // Left behind by a reboot or a killed keeper.
                if err.kind() == io::ErrorKind::ConnectionRefused {
                    let _ = std::fs::remove_file(&socket);
                }
                return Err(err.into());
            }
        };
        write_frame(&stream, b'A', b"")?;
        // A keeper serves one Konsol at a time and leaves others waiting.
        let welcome = receive_welcome(&stream, Duration::from_secs(1))?;
        Ok((stream, welcome))
    }
}

struct State {
    client: Option<UnixStream>,
    detached: Option<Instant>,
    /// Screen before the first byte of `recent`.
    base: vt100::Parser,
    base_used: bool,
    recent: Vec<u8>,
    exit: Option<(Option<i32>, bool)>,
    output_ended: bool,
    size: (u16, u16),
}

struct Shared {
    state: Mutex<State>,
    ended: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl State {
    fn send(&mut self, kind: u8, payload: &[u8]) {
        if let Some(client) = &self.client
            && write_frame(client, kind, payload).is_err()
        {
            self.client = None;
        }
    }

    fn output(&mut self, data: &[u8]) {
        self.recent.extend_from_slice(data);
        if self.recent.len() > 2 * REMEMBERED {
            let from = self.recent.len() - REMEMBERED;
            // Cut where no escape sequence or character is split.
            let rest = &self.recent[from..];
            let cut = rest
                .iter()
                .position(|b| *b == b'\n')
                .map(|i| i + 1)
                .into_iter()
                .chain(rest.windows(2).position(|w| w == b"\x1b["))
                .min()
                .unwrap_or(0);
            self.base.process(&self.recent[..from + cut]);
            self.base_used = true;
            self.recent.drain(..from + cut);
        }
        self.send(b'O', data);
    }

    /// Everything that a new Konsol needs to show the same screen.
    fn replay(&mut self) {
        if self.base_used {
            let screen = self.base.screen();
            let mut start = String::new();
            if screen.alternate_screen() {
                start.push_str("\x1b[?1049h");
            }
            start.push_str(&screen.state_formatted());
            self.send(b'P', start.as_bytes());
        }
        let recent = std::mem::take(&mut self.recent);
        for chunk in recent.chunks(64 * 1024) {
            self.send(b'P', chunk);
        }
        self.recent = recent;
    }

    /// Everything was said: hang up, which also ends the keeper.
    fn finish_if_done(&mut self) {
        if self.exit.is_some()
            && self.output_ended
            && let Some(client) = &self.client
        {
            let _ = client.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Body of a keeper process; `stdin` is the connection to Konsol.
pub fn run() -> Result<()> {
    // Leave the session of the terminal window, or closing it ends us too.
    let _ = rustix::process::setsid();
    let stdin = std::os::fd::AsFd::as_fd(&io::stdin()).try_clone_to_owned()?;
    let null = std::fs::File::open("/dev/null")?;
    rustix::stdio::dup2_stdin(&null)?;
    serve(UnixStream::from(stdin))
}

pub(crate) fn serve(first: UnixStream) -> Result<()> {
    let (kind, payload) = read_frame(&first)?;
    if kind != b'S' {
        bail!("expected a start request");
    }
    let start: Start = serde_json::from_slice(&payload)?;
    let request = start.request;
    let size = (request.rows.max(1), request.cols.max(1));
    let mut welcome = Welcome {
        version: VERSION,
        id: request.id.clone(),
        pid: None,
        rows: size.0,
        cols: size.1,
        interactive_shell: is_interactive_shell(&request.program, &request.args),
        meta: start.meta,
        error: None,
    };
    // Without a socket there is no answer, and Konsol runs the program itself.
    let listener = UnixListener::bind(&start.socket)?;
    let socket = RemoveOnDrop(start.socket.clone());
    let pty = match open_pty(&request) {
        Ok(pty) => pty,
        Err(err) => {
            // Before the answer, so that nobody sees a socket of nothing.
            drop(socket);
            welcome.error = Some(format!("{err:#}"));
            write_frame(&first, b'W', &serde_json::to_vec(&welcome)?)?;
            return Ok(());
        }
    };
    std::fs::set_permissions(&start.socket, std::fs::Permissions::from_mode(0o600))?;
    welcome.pid = pty.child.process_id();
    let (rows, cols) = (non_zero(size.0), non_zero(size.1));
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            client: None,
            detached: None,
            base: vt100::Parser::new(rows, cols, 0),
            base_used: false,
            recent: Vec::new(),
            exit: None,
            output_ended: false,
            size,
        }),
        ended: Condvar::new(),
    });

    let (mut reader, for_reader) = (pty.reader, Arc::clone(&shared));
    let pump = move || {
        let mut buf = [0; 16 * 1024];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            for_reader.lock().output(&buf[..n]);
        }
        let mut state = for_reader.lock();
        state.output_ended = true;
        state.finish_if_done();
        for_reader.ended.notify_all();
    };
    let (mut child, for_waiter) = (pty.child, Arc::clone(&shared));
    let wait = move || {
        let (code, success) = crate::exit_of(child.wait());
        // The last output belongs before the exit. A background process can
        // hold the terminal open, so do not insist.
        let state = for_waiter.lock();
        let (mut state, _) = for_waiter
            .ended
            .wait_timeout_while(state, Duration::from_millis(300), |s| !s.output_ended)
            .unwrap_or_else(|e| e.into_inner());
        state.exit = Some((code, success));
        state.send(b'X', &exit_payload(code, success));
        state.finish_if_done();
    };
    let (for_clock, pid, socket) = (Arc::clone(&shared), welcome.pid, start.socket);
    let clock = move || {
        loop {
            thread::sleep(Duration::from_secs(60));
            let state = for_clock.lock();
            if state.detached.is_some_and(|at| at.elapsed() > ABANDONED) {
                if let (Some(pid), None) = (pid, state.exit) {
                    kill_process_group(pid);
                }
                let _ = std::fs::remove_file(&socket);
                std::process::exit(0);
            }
        }
    };
    let small = || thread::Builder::new().stack_size(128 * 1024);
    // A program that does not read its input must not block the other frames.
    let (input, typed) = std::sync::mpsc::channel::<Vec<u8>>();
    let mut writer = pty.writer;
    let write = move || {
        for data in typed {
            let _ = writer.write_all(&data).and_then(|()| writer.flush());
        }
    };
    let mut client = first;
    // The first Konsol must know the process before any output arrives.
    let mut attached = attach(&shared, &client, &mut welcome);
    small().name("output".into()).spawn(pump)?;
    small().name("wait".into()).spawn(wait)?;
    small().name("input".into()).spawn(write)?;
    small().name("clock".into()).spawn(clock)?;

    loop {
        if attached.is_ok() {
            while let Ok((kind, payload)) = read_frame(&client) {
                match (kind, &payload[..]) {
                    (b'I', _) => {
                        let _ = input.send(payload);
                    }
                    (b'R', &[a, b, c, d]) => {
                        let size = (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
                        resize(&shared, &*pty.master, size);
                    }
                    (b'K', _) => {
                        if let (Some(pid), None) = (welcome.pid, shared.lock().exit) {
                            kill_process_group(pid);
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
        {
            let mut state = shared.lock();
            let told = state.exit.is_some() && attached.is_ok();
            state.client = None;
            state.detached.get_or_insert_with(Instant::now);
            if told {
                return Ok(());
            }
        }
        client = listener.accept()?.0;
        // Ask first: a Konsol that stopped waiting is not a client.
        wait_at_most(&client, Some(Duration::from_secs(2)));
        let asked = read_frame(&client).is_ok_and(|(kind, _)| kind == b'A');
        wait_at_most(&client, None);
        attached = if asked {
            attach(&shared, &client, &mut welcome)
        } else {
            Err(anyhow!("not a client"))
        };
    }
}

fn attach(shared: &Shared, stream: &UnixStream, welcome: &mut Welcome) -> Result<()> {
    let mut state = shared.lock();
    (welcome.rows, welcome.cols) = state.size;
    write_frame(stream, b'W', &serde_json::to_vec(welcome)?)?;
    state.client = Some(stream.try_clone()?);
    state.replay();
    if let Some((code, success)) = state.exit {
        state.send(b'X', &exit_payload(code, success));
    }
    if state.client.is_none() {
        bail!("Konsol went away");
    }
    state.detached = None;
    state.finish_if_done();
    Ok(())
}

fn resize(shared: &Shared, master: &dyn MasterPty, (rows, cols): (u16, u16)) {
    let (rows, cols) = (rows.max(1), cols.max(1));
    let _ = master.resize(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    });
    let mut state = shared.lock();
    state.size = (rows, cols);
    state.base.set_size(non_zero(rows), non_zero(cols));
}

fn non_zero(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file::<&Path>(self.0.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TerminalEvent, TerminalHandle};
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    struct Test {
        _tmp: tempfile::TempDir,
        keeper: Keeper,
        rx: UnboundedReceiver<TerminalEvent>,
        tx: tokio::sync::mpsc::UnboundedSender<TerminalEvent>,
    }

    impl Test {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let (tx, rx) = unbounded_channel();
            let keeper = Keeper {
                program: "/nonexistent".into(),
                args: Vec::new(),
                dir: tmp.path().join("terminals"),
            };
            Self {
                _tmp: tmp,
                keeper,
                rx,
                tx,
            }
        }

        /// The keeper runs in a thread here.
        fn start(&self, script: &str) -> Result<TerminalHandle> {
            let (ours, theirs) = UnixStream::pair()?;
            thread::spawn(move || serve(theirs));
            let req = SpawnRequest::new("term-9", "/bin/sh", std::env::temp_dir())
                .args(["-c", script])
                .size(10, 60);
            let meta = serde_json::json!({ "task": "t" });
            let welcome = self.keeper.request_start(&ours, req, "one", meta)?;
            TerminalHandle::from_keeper("one", ours, &welcome, 5000, self.tx.clone())
        }

        fn attach(&self) -> Result<(TerminalHandle, Value)> {
            TerminalHandle::attach(&self.keeper, "one", 5000, self.tx.clone())
        }
    }

    /// What the kernel does when Konsol dies.
    fn crash(handle: TerminalHandle) {
        handle.disconnect();
    }

    fn until(mut check: impl FnMut() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn shows(handle: &TerminalHandle, text: &str) {
        let start = Instant::now();
        while !handle.screen_text(true, 9999).contains(text) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "'{text}' is not shown: {:?} {:?}",
                handle.runtime(),
                handle.screen_text(true, 20)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_program_goes_on_after_a_crash_and_is_taken_over() {
        let mut t = Test::new();
        // Asks for the cursor position and copies text, both only once.
        let script = "stty -echo; printf '\\033[6n\\033]52;c;aGV5\\007ready\\n'; \
                      while read -r l; do echo \"got[$l]\" | tr -d '\\033'; done; exit 7";
        let first = t.start(script).unwrap();
        shows(&first, "ready");
        first.write_text("one", true).unwrap();
        shows(&first, "one]");
        assert!(t.attach().is_err(), "a second Konsol must not take over");
        let pid = first.pid().unwrap();
        crash(first);

        let (second, meta) = t.attach().unwrap();
        assert_eq!(meta["task"], "t");
        assert_eq!((second.id(), second.pid()), ("term-9", Some(pid)));
        shows(&second, "one]");
        second.resize(20, 70);
        second.write_text("two", true).unwrap();
        shows(&second, "got[two]");
        let mut copies = 0;
        while let Ok(event) = t.rx.try_recv() {
            copies += usize::from(matches!(event, TerminalEvent::ClipboardCopy { .. }));
        }
        assert_eq!(copies, 1, "old output must not act again");

        second.write(b"\x04").unwrap();
        until(|| !second.is_alive());
        assert_eq!(second.runtime().exit_code, Some(7));
        until(|| t.keeper.kept().is_empty());
    }

    #[test]
    fn long_output_and_full_screen_programs_look_the_same_afterwards() {
        let t = Test::new();
        let script = "printf '\\033[?1049h\\033[?2004h\\033[2;3HTOP'; i=0; \
                      while [ $i -lt 60000 ]; do i=$((i+1)); \
                      printf '\\033[5;1H\\033[3%dmrow number ğ %d of many\\033[K' $((i%7)) $i; done; \
                      printf '\\033[7;1Hdone'; exec sleep 60";
        let first = t.start(script).unwrap();
        crash(first);
        thread::sleep(Duration::from_millis(100));
        let (second, _) = t.attach().unwrap();
        shows(&second, "done");
        let before = second.with_screen(|s| (s.state_formatted(), s.alternate_screen()));
        assert!(before.1 && second.with_screen(|s| s.bracketed_paste()));
        crash(second);
        let (third, _) = t.attach().unwrap();
        shows(&third, "done");
        let after = third.with_screen(|s| (s.state_formatted(), s.alternate_screen()));
        assert_eq!(before, after);
        assert!(third.screen_text(false, 50).contains("  TOP"));

        // Asking for the end really ends the program.
        let pid = third.pid().unwrap().to_string();
        third.kill();
        until(|| {
            let out = std::process::Command::new("ps").args(["-p", &pid]).output();
            !out.unwrap().status.success() && t.keeper.kept().is_empty()
        });
    }

    #[test]
    fn a_program_that_ended_unseen_is_still_reported() {
        let t = Test::new();
        let first = t.start("sleep 0.3; echo finished; exit 3").unwrap();
        crash(first);
        thread::sleep(Duration::from_millis(900));
        let (second, _) = t.attach().unwrap();
        shows(&second, "finished");
        until(|| !second.is_alive());
        assert_eq!(second.runtime().exit_code, Some(3));
        until(|| t.keeper.kept().is_empty());
    }

    #[test]
    fn missing_programs_and_dead_sockets_are_reported() {
        let t = Test::new();
        let (ours, theirs) = UnixStream::pair().unwrap();
        thread::spawn(move || serve(theirs));
        let req = SpawnRequest::new("x", "/nonexistent/program", std::env::temp_dir());
        let err = t.keeper.request_start(&ours, req, "bad", Value::Null);
        assert!(err.err().unwrap().is::<ProgramFailed>());
        drop(UnixListener::bind(t.keeper.dir.join("old.sock")).unwrap());
        assert_eq!(t.keeper.kept(), ["old"]);
        // A program that another test is just starting may still hold it.
        until(|| t.keeper.connect("old").is_err() && t.keeper.kept().is_empty());
    }

    #[test]
    fn a_program_that_ignores_input_and_signals_can_still_be_ended() {
        let t = Test::new();
        let script = "trap '' HUP TERM; (trap '' HUP TERM; exec sleep 60) & echo up; sleep 60";
        let handle = t.start(script).unwrap();
        shows(&handle, "up");
        for _ in 0..40 {
            handle.write(&[b'x'; 4096]).unwrap();
        }
        let pid = rustix::process::Pid::from_raw(handle.pid().unwrap() as i32).unwrap();
        handle.kill();
        until(|| rustix::process::test_kill_process_group(pid).is_err());
        until(|| t.keeper.kept().is_empty());
    }
}
