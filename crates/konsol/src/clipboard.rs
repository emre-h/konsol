//! Cross-platform clipboard support (native OS clipboard + OSC 52 fallback).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use konsol_core::base64_encode;

/// A clipboard program that takes longer hangs, for example because the
/// connection to its screen is gone.
const PATIENCE: Duration = Duration::from_millis(700);

/// Text copied without a clipboard program is there as long as this is.
static OWN: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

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
    let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    if own.is_none() {
        *own = arboard::Clipboard::new().ok();
    }
    let Some(clipboard) = own.as_mut() else {
        return false;
    };
    #[cfg(target_os = "linux")]
    {
        use arboard::{LinuxClipboardKind, SetExtLinux};
        let primary = clipboard.set().clipboard(LinuxClipboardKind::Primary);
        let _ = primary.text(text);
    }
    clipboard.set_text(text).is_ok()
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
    arboard::Clipboard::new().ok()?.get_text().ok()
}

/// Files that were copied in a file manager.
pub fn read_files() -> Option<Vec<PathBuf>> {
    let files = arboard::Clipboard::new().ok()?.get().file_list().ok()?;
    let there: Vec<PathBuf> = files.into_iter().filter(|f| f.exists()).collect();
    (!there.is_empty()).then_some(there)
}

/// The picture in the clipboard as PNG.
pub fn read_picture() -> Option<Vec<u8>> {
    let own = || {
        let picture = arboard::Clipboard::new().ok()?.get_image().ok()?;
        let (width, height) = (picture.width as u32, picture.height as u32);
        to_png(width, height, &picture.bytes)
    };
    own().or_else(|| {
        // Some Wayland desktops only give it to a program with a window.
        let tools: [(&str, &[&str]); 2] = [
            ("wl-paste", &["--type", "image/png"]),
            (
                "xclip",
                &["-selection", "clipboard", "-t", "image/png", "-o"],
            ),
        ];
        tools
            .iter()
            .filter(|_| cfg!(target_os = "linux"))
            .filter_map(|(program, args)| capture(program, args))
            .find(|bytes| bytes.starts_with(b"\x89PNG"))
    })
}

fn to_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(rgba).ok()?;
    writer.finish().ok()?;
    Some(out)
}

fn capture_cmd(program: &str, args: &[&str]) -> Option<String> {
    let bytes = capture(program, args)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn capture(program: &str, args: &[&str]) -> Option<Vec<u8>> {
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
    let deadline = Instant::now() + PATIENCE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                if !status.success() {
                    return None;
                }
                return Some(out);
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
    // tmux drops the sequence of programs unless it is set up otherwise, but
    // passes on what it is given this way.
    if std::env::var_os("TMUX").is_some() && pipe_to_cmd("tmux", &["load-buffer", "-w", "-"], text)
    {
        return;
    }
    let seq = osc52(text, std::env::var_os("STY").is_some());
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

fn osc52(text: &str, in_screen: bool) -> String {
    let seq = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    if !in_screen {
        return seq;
    }
    // GNU screen passes on only what is wrapped, in short pieces.
    let bytes = seq.as_bytes().chunks(200);
    bytes
        .map(|part| format!("\x1bP{}\x1b\\", String::from_utf8_lossy(part)))
        .collect()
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
        let text = text.to_string();
        std::thread::spawn(move || stdin.write_all(text.as_bytes()));
    }
    let deadline = Instant::now() + PATIENCE;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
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

    #[test]
    fn pictures_and_sequences_are_well_formed() {
        let png = to_png(2, 1, &[255, 0, 0, 255, 0, 255, 0, 128]).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(&png))
            .read_info()
            .unwrap();
        let mut out = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut out).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(out, [255, 0, 0, 255, 0, 255, 0, 128]);
        assert_eq!(to_png(2, 2, &[0; 3]), None);

        assert_eq!(osc52("hi", false), "\x1b]52;c;aGk=\x07");
        let long = osc52(&"x".repeat(1000), true);
        let parts: Vec<&str> = long.split("\x1b\\").filter(|p| !p.is_empty()).collect();
        assert!(parts.len() > 5 && parts.iter().all(|p| p.starts_with("\x1bP")));
        let joined: String = parts.iter().map(|p| &p[2..]).collect();
        assert_eq!(joined, osc52(&"x".repeat(1000), false));
    }

    #[test]
    fn a_clipboard_program_that_hangs_does_not_stop_konsol() {
        let start = Instant::now();
        assert!(!pipe_to_cmd("sleep", &["30"], &"x".repeat(1 << 20)));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
