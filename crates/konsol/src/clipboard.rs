//! Cross-platform clipboard support (native OS clipboard + OSC 52 fallback).

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Copy `text` to the system clipboard.
///
/// Tries the native OS clipboard tool (`pbcopy` on macOS, `wl-copy` / `xclip` /
/// `xsel` on Linux) and returns `true` if a clipboard backend accepted it.
#[cfg_attr(test, allow(dead_code))]
pub fn copy_to_system_clipboard(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        if pipe_to_cmd("pbcopy", &[], text) {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Also the selection that the middle mouse button and Shift+Insert
        // paste, as other terminals do.
        let tools: [(&str, [&[&str]; 2]); 3] = [
            ("wl-copy", [&[], &["--primary"]]),
            (
                "xclip",
                [&["-selection", "clipboard"], &["-selection", "primary"]],
            ),
            (
                "xsel",
                [&["--clipboard", "--input"], &["--primary", "--input"]],
            ),
        ];
        for (program, [clipboard, primary]) in tools {
            if pipe_to_cmd(program, clipboard, text) {
                pipe_to_cmd(program, primary, text);
                return true;
            }
        }
    }
    false
}

/// Read text from the system clipboard. Used by Ctrl/Cmd+V inside Konsol's
/// own input fields (terminal paste still arrives via bracketed-paste events).
#[cfg_attr(test, allow(dead_code))]
pub fn read_from_system_clipboard() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        if let Some(text) = capture_cmd("pbpaste", &[]) {
            return Some(text);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(text) = capture_cmd("wl-paste", &["--no-newline"]) {
            return Some(text);
        }
        if let Some(text) = capture_cmd("xclip", &["-selection", "clipboard", "-o"]) {
            return Some(text);
        }
        if let Some(text) = capture_cmd("xsel", &["--clipboard", "--output"]) {
            return Some(text);
        }
    }
    None
}

fn capture_cmd(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(700);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

/// Emit an OSC 52 sequence to stdout so the host terminal (Ghostty, iTerm2,
/// Kitty, WezTerm, Alacritty, tmux) also updates its clipboard even over SSH.
#[cfg_attr(test, allow(dead_code))]
pub fn write_osc52_to_host_terminal(text: &str) {
    if text.is_empty() || text.len() > 256 * 1024 {
        return;
    }
    let encoded = base64_encode(text.as_bytes());
    let seq = format!("\x1b]52;c;{encoded}\x07");
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

fn pipe_to_cmd(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

/// Minimal dependency-free RFC 4648 base64 encoder for OSC 52.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_known_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
    }
}
