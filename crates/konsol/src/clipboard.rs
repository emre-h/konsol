//! Cross-platform clipboard support (native OS clipboard + OSC 52 fallback).

use std::io::Write;
use std::process::{Command, Stdio};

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
        if pipe_to_cmd("wl-copy", &[], text)
            || pipe_to_cmd("xclip", &["-selection", "clipboard"], text)
            || pipe_to_cmd("xsel", &["--clipboard", "--input"], text)
        {
            return true;
        }
    }
    false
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
