//! Fits a finished frame to what the host terminal can show.

use ratatui::buffer::Buffer;
use ratatui::style::Color;

use crate::render::color_rgb;
use crate::theme::Theme;

/// Colors the host terminal understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ColorDepth {
    Sixteen,
    Indexed,
    True,
}

/// Tell from the environment. When in doubt fewer colors, as a terminal that
/// does not know RGB colors shows wrong ones or blinking text.
pub fn detect_depth(var: impl Fn(&str) -> Option<String>) -> ColorDepth {
    let get = |key: &str| var(key).unwrap_or_default().to_ascii_lowercase();
    let set = |key: &str| !get(key).is_empty();
    let term = get("TERM");
    if matches!(term.as_str(), "linux" | "dumb" | "vt100" | "vt220") {
        return ColorDepth::Sixteen;
    }
    // GNU screen passes on the COLORTERM of a terminal it does not match.
    if term.starts_with("screen") && !set("TMUX") {
        return ColorDepth::Indexed;
    }
    let known_term = [
        "direct",
        "truecolor",
        "24bit",
        "kitty",
        "ghostty",
        "alacritty",
        "wezterm",
        "foot",
        "contour",
        "rio",
    ];
    let known_program = [
        "iterm.app",
        "wezterm",
        "ghostty",
        "vscode",
        "hyper",
        "tabby",
        "warpterminal",
        "rio",
    ];
    if matches!(get("COLORTERM").as_str(), "truecolor" | "24bit")
        || known_term.iter().any(|t| term.contains(t))
        || known_program.contains(&get("TERM_PROGRAM").as_str())
        || get("VTE_VERSION").parse().is_ok_and(|v: u32| v >= 3600)
        || set("KONSOLE_VERSION")
        || set("WT_SESSION")
    {
        ColorDepth::True
    } else if term.contains("256") || set("TMUX") {
        ColorDepth::Indexed
    } else {
        ColorDepth::Sixteen
    }
}

fn distance(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
    let part = |a: u8, b: u8| u32::from(a.abs_diff(b)).pow(2);
    part(a.0, b.0) + part(a.1, b.1) + part(a.2, b.2)
}

/// Nearest of the fixed colors; the first 16 differ between terminals.
fn to_indexed(rgb: (u8, u8, u8)) -> u8 {
    let level = |v: u8| match v {
        0..=47 => 0,
        48..=114 => 1,
        _ => (v - 35) / 40,
    };
    let cube = 16 + 36 * level(rgb.0) + 6 * level(rgb.1) + level(rgb.2);
    let average = ((u16::from(rgb.0) + u16::from(rgb.1) + u16::from(rgb.2)) / 3) as u8;
    let gray = 232 + (average.saturating_sub(3) / 10).min(23);
    let off = |i: u8| distance(rgb, color_rgb(Color::Indexed(i), rgb));
    if off(gray) < off(cube) { gray } else { cube }
}

fn nearest(rgb: (u8, u8, u8), count: u8) -> u8 {
    let off = |i: &u8| distance(rgb, color_rgb(Color::Indexed(*i), rgb));
    (0..count).min_by_key(off).unwrap_or(0)
}

/// Replace colors that the terminal cannot show. `console` is the Linux
/// console, whose font lacks some characters.
pub fn fit_frame(buf: &mut Buffer, depth: ColorDepth, console: bool, theme: &Theme) {
    if depth == ColorDepth::True && !console {
        return;
    }
    for cell in &mut buf.content {
        match depth {
            ColorDepth::True => {}
            ColorDepth::Indexed => {
                for color in [&mut cell.fg, &mut cell.bg] {
                    if let Color::Rgb(r, g, b) = *color {
                        *color = Color::Indexed(to_indexed((r, g, b)));
                    }
                }
            }
            ColorDepth::Sixteen => {
                let rgb = |c: Color| color_rgb(c, (0, 0, 0));
                let (front, back) = (cell.fg, cell.bg);
                let selected = back == theme.selection_bg && back != theme.surface;
                // Backgrounds have no bright variants on many of them.
                let bg = if selected { 4 } else { nearest(rgb(back), 8) };
                let mut fg = match front {
                    Color::Indexed(i @ 0..=15) => i,
                    _ => nearest(rgb(front), 16),
                };
                if fg == bg && front != back {
                    // Such as borders, which are just a little lighter.
                    fg = if bg == 0 { 8 } else { 15 };
                }
                (cell.fg, cell.bg) = (Color::Indexed(fg), Color::Indexed(bg));
            }
        }
        if console {
            let plain = match cell.symbol() {
                "╭" => "┌",
                "╮" => "┐",
                "╰" => "└",
                "╯" => "┘",
                "▸" | "▶" | "❯" => ">",
                "◀" => "<",
                "●" | "◆" | "▪" => "*",
                "○" | "◇" => "o",
                "…" => "~",
                "▍" => "|",
                _ => continue,
            };
            cell.set_symbol(plain);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    #[test]
    fn terminals_get_the_colors_they_know() {
        let detect = |vars: &[(&str, &str)]| {
            detect_depth(|key| {
                let found = vars.iter().find(|(k, _)| *k == key);
                found.map(|(_, v)| v.to_string())
            })
        };
        let x = ("TERM", "xterm-256color");
        use ColorDepth::{Indexed, Sixteen, True};
        for (vars, want) in [
            // Terminal.app before and after it learned RGB colors.
            (vec![x, ("TERM_PROGRAM", "Apple_Terminal")], Indexed),
            (
                vec![
                    x,
                    ("TERM_PROGRAM", "Apple_Terminal"),
                    ("COLORTERM", "truecolor"),
                ],
                True,
            ),
            (vec![x, ("TERM_PROGRAM", "iTerm.app")], True),
            (vec![x, ("VTE_VERSION", "7600")], True),
            (vec![x, ("VTE_VERSION", "3400")], Indexed),
            (vec![("TERM", "xterm-kitty")], True),
            (vec![("TERM", "xterm-ghostty")], True),
            (vec![x], Indexed),
            (
                vec![
                    ("TERM", "tmux-256color"),
                    ("TMUX", "x"),
                    ("COLORTERM", "truecolor"),
                ],
                True,
            ),
            (
                vec![
                    ("TERM", "screen-256color"),
                    ("TMUX", "x"),
                    ("COLORTERM", "truecolor"),
                ],
                True,
            ),
            (
                vec![
                    ("TERM", "screen.xterm-256color"),
                    ("COLORTERM", "truecolor"),
                ],
                Indexed,
            ),
            (vec![("TERM", "linux"), ("COLORTERM", "truecolor")], Sixteen),
            (vec![("TERM", "xterm")], Sixteen),
            (vec![], Sixteen),
        ] {
            assert_eq!(detect(&vars), want, "{vars:?}");
        }
    }

    #[test]
    fn nearest_fixed_colors_are_found() {
        for i in 16..=255u8 {
            let rgb = color_rgb(Color::Indexed(i), (0, 0, 0));
            let found = color_rgb(Color::Indexed(to_indexed(rgb)), (0, 0, 0));
            assert_eq!(found, rgb, "{i}");
        }
        // Never far from the best possible one.
        for rgb in [
            (19, 24, 34),
            (13, 16, 23),
            (122, 162, 247),
            (48, 60, 80),
            (250, 3, 99),
        ] {
            let off = |i: u8| distance(rgb, color_rgb(Color::Indexed(i), rgb));
            let best = (16..=255).map(off).min().unwrap();
            assert_eq!(off(to_indexed(rgb)), best, "{rgb:?}");
        }
    }

    #[test]
    fn frames_stay_readable_with_few_colors() {
        let theme = Theme::dark();
        let mut start = Buffer::empty(Rect::new(0, 0, 3, 1));
        for (x, fg, bg) in [
            (0, theme.text, theme.surface),
            (1, theme.border, theme.surface),
            (2, theme.selection_fg, theme.selection_bg),
        ] {
            start[(x, 0)].set_symbol("╭").set_fg(fg).set_bg(bg);
        }
        for depth in [ColorDepth::Sixteen, ColorDepth::Indexed] {
            let mut buf = start.clone();
            fit_frame(&mut buf, depth, depth == ColorDepth::Sixteen, &theme);
            for cell in &buf.content {
                assert!(!matches!(cell.fg, Color::Rgb(..)) && cell.fg != cell.bg);
                assert!(!matches!(cell.bg, Color::Rgb(..)));
            }
            assert_ne!(buf[(0, 0)].bg, buf[(2, 0)].bg, "selection is visible");
            let corner = if depth == ColorDepth::Sixteen {
                "┌"
            } else {
                "╭"
            };
            assert_eq!(buf[(0, 0)].symbol(), corner);
        }
        let mut same = start.clone();
        fit_frame(&mut same, ColorDepth::True, false, &theme);
        assert_eq!(same, start);
    }
}
