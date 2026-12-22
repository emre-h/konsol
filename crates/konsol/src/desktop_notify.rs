//! Notifications outside the Konsol window.

use std::process::{Command, Stdio};

/// How a notification reaches the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A helper program was started.
    Program,
    /// Bytes for the host terminal, which shows the notification itself. Also
    /// works over SSH; terminals without support ignore them.
    Terminal(String),
}

/// One plain line: no control characters that a terminal could act on.
pub(crate) fn plain(text: &str, max: usize) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

fn program(title: &str, body: &str) -> Option<Command> {
    let env = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    if env("SSH_CONNECTION") || env("SSH_TTY") {
        return None;
    }
    if cfg!(target_os = "macos") {
        let mut cmd = Command::new("osascript");
        cmd.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            title,
            body,
        ]);
        Some(cmd)
    } else if env("DISPLAY") || env("WAYLAND_DISPLAY") {
        let mut cmd = Command::new("notify-send");
        // The body may contain markup.
        let body = body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        cmd.args(["--app-name=Konsol", "--", title, &body]);
        Some(cmd)
    } else {
        None
    }
}

pub(crate) fn send(title: &str, body: &str) -> Delivery {
    let (title, body) = (plain(title, 80), plain(body, 200));
    if !cfg!(test)
        && let Some(mut cmd) = program(&title, &body)
        && let Ok(mut child) = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Delivery::Program;
    }
    Delivery::Terminal(format!("\x1b]9;{title}: {body}\x07\x07"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_cannot_smuggle_terminal_sequences() {
        assert_eq!(plain("a\x1b]0;x\x07b\n c", 80), "a ]0;x b c");
        assert_eq!(plain("abcdef", 4), "abc…");
        let Delivery::Terminal(bytes) = send("t\x07", "b\x1b[2J") else {
            panic!("tests never start programs");
        };
        assert_eq!(bytes, "\x1b]9;t: b [2J\x07\x07");
    }
}
