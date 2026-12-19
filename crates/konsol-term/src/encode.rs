//! Translate keyboard input into the byte sequences a terminal program expects.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

fn modifier_param(mods: KeyModifiers) -> Option<u8> {
    let mut m = 0u8;
    if mods.contains(KeyModifiers::SHIFT) {
        m += 1;
    }
    if mods.contains(KeyModifiers::ALT) {
        m += 2;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        m += 4;
    }
    if m == 0 { None } else { Some(m + 1) }
}

/// Encode a crossterm key event for a PTY running in xterm mode.
pub fn encode_key(key: &KeyEvent) -> Vec<u8> {
    encode_key_with_mode(key, false)
}

/// Encode a crossterm key event respecting DECCKM (application cursor mode).
pub fn encode_key_with_mode(key: &KeyEvent, app_cursor: bool) -> Vec<u8> {
    let mods = key.modifiers;
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let shift = mods.contains(KeyModifiers::SHIFT);

    // Cursor / navigation keys with optional xterm modifier parameter.
    let csi_tilde = |code: u16, mods: KeyModifiers| -> Vec<u8> {
        match modifier_param(mods) {
            Some(m) => format!("\x1b[{code};{m}~").into_bytes(),
            None => format!("\x1b[{code}~").into_bytes(),
        }
    };
    let csi_letter = |letter: char, mods: KeyModifiers| -> Vec<u8> {
        match modifier_param(mods) {
            Some(m) => format!("\x1b[1;{m}{letter}").into_bytes(),
            None if app_cursor => format!("\x1bO{letter}").into_bytes(),
            None => format!("\x1b[{letter}").into_bytes(),
        }
    };

    match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                let lower = c.to_ascii_lowercase();
                let byte: Option<u8> = match lower {
                    'a'..='z' => Some(lower as u8 - b'a' + 1),
                    ' ' | '@' => Some(0),
                    '[' => Some(27),
                    '\\' => Some(28),
                    ']' => Some(29),
                    '^' => Some(30),
                    '_' => Some(31),
                    '?' => Some(127),
                    _ => None,
                };
                if let Some(b) = byte {
                    let mut out = Vec::with_capacity(2);
                    if alt {
                        out.push(0x1b);
                    }
                    out.push(b);
                    return out;
                }
            }
            let mut out = Vec::with_capacity(6);
            if alt {
                out.push(0x1b);
            }
            let mut buf = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            out
        }
        KeyCode::Enter => {
            if alt || (shift && !ctrl) {
                vec![0x1b, b'\r']
            } else {
                vec![b'\r']
            }
        }
        KeyCode::Tab => {
            if shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            }
        }
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => {
            if ctrl {
                vec![0x08]
            } else if alt {
                vec![0x1b, 0x7f]
            } else {
                vec![0x7f]
            }
        }
        KeyCode::Esc => {
            if alt {
                vec![0x1b, 0x1b]
            } else {
                vec![0x1b]
            }
        }
        KeyCode::Up => csi_letter('A', mods),
        KeyCode::Down => csi_letter('B', mods),
        KeyCode::Right => csi_letter('C', mods),
        KeyCode::Left => csi_letter('D', mods),
        KeyCode::Home => csi_letter('H', mods),
        KeyCode::End => csi_letter('F', mods),
        KeyCode::Insert => csi_tilde(2, mods),
        KeyCode::Delete => csi_tilde(3, mods),
        KeyCode::PageUp => csi_tilde(5, mods),
        KeyCode::PageDown => csi_tilde(6, mods),
        KeyCode::F(n) => match n {
            1..=4 => {
                let letter = match n {
                    1 => 'P',
                    2 => 'Q',
                    3 => 'R',
                    _ => 'S',
                };
                match modifier_param(mods) {
                    Some(m) => format!("\x1b[1;{m}{letter}").into_bytes(),
                    None => format!("\x1bO{letter}").into_bytes(),
                }
            }
            _ => {
                let code = match n {
                    5 => 15,
                    6 => 17,
                    7 => 18,
                    8 => 19,
                    9 => 20,
                    10 => 21,
                    11 => 23,
                    12 => 24,
                    _ => return vec![],
                };
                csi_tilde(code, mods)
            }
        },
        _ => vec![],
    }
}

/// Encode a mouse event for a child PTY according to its active VT mouse
/// protocol mode and encoding. Returns an empty `Vec` when the child has not
/// requested reporting for this event kind.
pub fn encode_mouse(
    kind: MouseEventKind,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
) -> Vec<u8> {
    if mode == MouseProtocolMode::None {
        return Vec::new();
    }
    let (mut cb, is_release): (u8, bool) = match kind {
        MouseEventKind::Down(MouseButton::Left) => (0, false),
        MouseEventKind::Down(MouseButton::Middle) => (1, false),
        MouseEventKind::Down(MouseButton::Right) => (2, false),
        MouseEventKind::Up(MouseButton::Left) => {
            if mode == MouseProtocolMode::Press {
                return Vec::new();
            }
            (0, true)
        }
        MouseEventKind::Up(MouseButton::Middle) => {
            if mode == MouseProtocolMode::Press {
                return Vec::new();
            }
            (1, true)
        }
        MouseEventKind::Up(MouseButton::Right) => {
            if mode == MouseProtocolMode::Press {
                return Vec::new();
            }
            (2, true)
        }
        MouseEventKind::Drag(btn) => {
            if !matches!(
                mode,
                MouseProtocolMode::ButtonMotion | MouseProtocolMode::AnyMotion
            ) {
                return Vec::new();
            }
            let base = match btn {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
            };
            (base + 32, false)
        }
        MouseEventKind::Moved => {
            if mode != MouseProtocolMode::AnyMotion {
                return Vec::new();
            }
            (35, false)
        }
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        _ => return Vec::new(),
    };
    if modifiers.contains(KeyModifiers::SHIFT) {
        cb |= 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        cb |= 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        cb |= 16;
    }
    let x = col.saturating_add(1);
    let y = row.saturating_add(1);
    match encoding {
        MouseProtocolEncoding::Sgr => {
            let suffix = if is_release { 'm' } else { 'M' };
            format!("\x1b[<{cb};{x};{y}{suffix}").into_bytes()
        }
        MouseProtocolEncoding::Default => {
            let btn = if is_release { 3 | (cb & 28) } else { cb };
            let cx = (x as u32 + 32).min(255) as u8;
            let cy = (y as u32 + 32).min(255) as u8;
            vec![0x1b, b'[', b'M', btn.saturating_add(32), cx, cy]
        }
        MouseProtocolEncoding::Utf8 => {
            let btn = if is_release { 3 | (cb & 28) } else { cb };
            let mut out = vec![0x1b, b'[', b'M'];
            let mut buf = [0u8; 4];
            if let Some(c) = char::from_u32(btn as u32 + 32) {
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            if let Some(c) = char::from_u32((x as u32 + 32).min(2047)) {
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            if let Some(c) = char::from_u32((y as u32 + 32).min(2047)) {
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            out
        }
    }
}

/// Encode a human-friendly key name such as `ctrl-c`, `up` or `f5`.
pub fn named_key(name: &str) -> Result<Vec<u8>, String> {
    let raw = name.trim().to_ascii_lowercase();
    let normalized = raw.replace(['_', ' '], "-");
    let bytes: Vec<u8> = match normalized.as_str() {
        "enter" | "return" | "cr" => b"\r".to_vec(),
        "esc" | "escape" => b"\x1b".to_vec(),
        "tab" => b"\t".to_vec(),
        "backtab" | "shift-tab" => b"\x1b[Z".to_vec(),
        "backspace" | "bs" => vec![0x7f],
        "space" => b" ".to_vec(),
        "delete" | "del" => b"\x1b[3~".to_vec(),
        "insert" | "ins" => b"\x1b[2~".to_vec(),
        "up" => b"\x1b[A".to_vec(),
        "down" => b"\x1b[B".to_vec(),
        "right" => b"\x1b[C".to_vec(),
        "left" => b"\x1b[D".to_vec(),
        "home" => b"\x1b[H".to_vec(),
        "end" => b"\x1b[F".to_vec(),
        "pageup" | "pgup" => b"\x1b[5~".to_vec(),
        "pagedown" | "pgdn" => b"\x1b[6~".to_vec(),
        "f1" => b"\x1bOP".to_vec(),
        "f2" => b"\x1bOQ".to_vec(),
        "f3" => b"\x1bOR".to_vec(),
        "f4" => b"\x1bOS".to_vec(),
        "f5" => b"\x1b[15~".to_vec(),
        "f6" => b"\x1b[17~".to_vec(),
        "f7" => b"\x1b[18~".to_vec(),
        "f8" => b"\x1b[19~".to_vec(),
        "f9" => b"\x1b[20~".to_vec(),
        "f10" => b"\x1b[21~".to_vec(),
        "f11" => b"\x1b[23~".to_vec(),
        "f12" => b"\x1b[24~".to_vec(),
        _ => {
            if let Some(rest) = normalized
                .strip_prefix("ctrl-")
                .or_else(|| normalized.strip_prefix("c-"))
            {
                let mut chars = rest.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    let lower = c.to_ascii_lowercase();
                    match lower {
                        'a'..='z' => vec![lower as u8 - b'a' + 1],
                        '@' | ' ' => vec![0],
                        '[' => vec![27],
                        '\\' => vec![28],
                        ']' => vec![29],
                        '^' => vec![30],
                        '_' => vec![31],
                        '?' => vec![127],
                        _ => return Err(format!("unsupported control key '{name}'")),
                    }
                } else {
                    return Err(format!("unsupported key name '{name}'"));
                }
            } else {
                let mut chars = normalized.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf).as_bytes().to_vec()
                } else {
                    return Err(format!(
                        "unknown key name '{name}' (try enter, esc, tab, up, down, left, right, ctrl-c, f1..f12)"
                    ));
                }
            }
        }
    };
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn plain_chars() {
        assert_eq!(
            encode_key(&key(KeyCode::Char('a'), KeyModifiers::NONE)),
            b"a"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            b"A"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('é'), KeyModifiers::NONE)),
            "é".as_bytes()
        );
    }

    #[test]
    fn control_and_alt() {
        assert_eq!(
            encode_key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            vec![3]
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            vec![4]
        );
        assert_eq!(
            encode_key(&key(KeyCode::Char('x'), KeyModifiers::ALT)),
            b"\x1bx"
        );
        assert_eq!(
            encode_key(&key(
                KeyCode::Char('b'),
                KeyModifiers::CONTROL | KeyModifiers::ALT
            )),
            vec![0x1b, 2]
        );
    }

    #[test]
    fn navigation_with_modifiers() {
        assert_eq!(encode_key(&key(KeyCode::Up, KeyModifiers::NONE)), b"\x1b[A");
        assert_eq!(
            encode_key(&key(KeyCode::Up, KeyModifiers::CONTROL)),
            b"\x1b[1;5A"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Up, KeyModifiers::SHIFT)),
            b"\x1b[1;2A"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Delete, KeyModifiers::NONE)),
            b"\x1b[3~"
        );
        assert_eq!(
            encode_key(&key(KeyCode::F(5), KeyModifiers::NONE)),
            b"\x1b[15~"
        );
        assert_eq!(
            encode_key(&key(KeyCode::F(1), KeyModifiers::NONE)),
            b"\x1bOP"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Tab, KeyModifiers::SHIFT)),
            b"\x1b[Z"
        );
        assert_eq!(
            encode_key_with_mode(&key(KeyCode::Up, KeyModifiers::NONE), true),
            b"\x1bOA"
        );
        assert_eq!(
            encode_key(&key(KeyCode::Enter, KeyModifiers::SHIFT)),
            b"\x1b\r"
        );
    }

    #[test]
    fn sgr_mouse_encoding() {
        let down = encode_mouse(
            MouseEventKind::Down(MouseButton::Left),
            KeyModifiers::NONE,
            9,
            4,
            MouseProtocolMode::PressRelease,
            MouseProtocolEncoding::Sgr,
        );
        assert_eq!(down, b"\x1b[<0;10;5M");
        let up = encode_mouse(
            MouseEventKind::Up(MouseButton::Left),
            KeyModifiers::NONE,
            9,
            4,
            MouseProtocolMode::PressRelease,
            MouseProtocolEncoding::Sgr,
        );
        assert_eq!(up, b"\x1b[<0;10;5m");
        let wheel = encode_mouse(
            MouseEventKind::ScrollUp,
            KeyModifiers::NONE,
            2,
            3,
            MouseProtocolMode::Press,
            MouseProtocolEncoding::Sgr,
        );
        assert_eq!(wheel, b"\x1b[<64;3;4M");
    }
}
