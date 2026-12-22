//! Keep the computer awake while agents work.
//!
//! The operating system's own helper holds the lock, and the lock also ends
//! when Konsol is killed: on Linux the helper waits on a pipe that closes with
//! Konsol, on macOS it watches Konsol's process id.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Short pauses between turns must not release and take the lock each time.
const LINGER: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct Awake {
    helper: Option<Child>,
    last_work: Option<Instant>,
    /// The helper is missing or refuses; do not start it on every tick.
    unavailable: bool,
}

impl Awake {
    pub fn is_held(&self) -> bool {
        self.helper.is_some()
    }

    /// Call regularly with whether an agent works right now.
    pub fn update(&mut self, enabled: bool, working: bool) {
        let now = Instant::now();
        if working {
            self.last_work = Some(now);
        }
        if let Some(child) = &mut self.helper
            && !matches!(child.try_wait(), Ok(None))
        {
            tracing::warn!("sleep inhibitor ended by itself; not trying again");
            self.helper = None;
            self.unavailable = true;
        }
        let wanted = enabled && self.last_work.is_some_and(|t| now - t < LINGER);
        if !wanted {
            self.release();
        } else if self.helper.is_none() && !self.unavailable {
            self.helper = spawn_helper();
            self.unavailable = self.helper.is_none();
        }
    }

    pub fn release(&mut self) {
        let Some(mut child) = self.helper.take() else {
            return;
        };
        if child.stdin.take().is_none() {
            let _ = child.kill();
        }
        // With its pipe closed the Linux helper ends by itself.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        self.release();
    }
}

fn helper_command() -> Option<Command> {
    if cfg!(target_os = "macos") {
        let mut cmd = Command::new("caffeinate");
        cmd.args(["-i", "-w", &std::process::id().to_string()]);
        cmd.stdin(Stdio::null());
        Some(cmd)
    } else if cfg!(target_os = "linux") {
        let mut cmd = Command::new("systemd-inhibit");
        cmd.args([
            "--what=idle:sleep",
            "--mode=block",
            "--who=Konsol",
            "--why=Coding agents are working",
            "cat",
        ]);
        cmd.stdin(Stdio::piped());
        Some(cmd)
    } else {
        None
    }
}

fn spawn_helper() -> Option<Child> {
    if cfg!(test) {
        return None;
    }
    let mut cmd = helper_command()?;
    // Ctrl+C in the terminal must not reach it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .inspect_err(|err| tracing::info!("cannot keep the computer awake: {err}"))
        .ok()
}
