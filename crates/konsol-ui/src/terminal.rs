//! Renders a `vt100::Screen` into a ratatui buffer with width-aligned cells.

use konsol_term::TerminalHandle;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::render::color_rgb;
use crate::theme::Theme;

fn map_color(color: vt100::Color, default: Color) -> Color {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// `fg` mixed with the background behind it.
fn faint(fg: Color, bg: Color) -> Color {
    let (fg, bg) = (color_rgb(fg, (0, 0, 0)), color_rgb(bg, (0, 0, 0)));
    let mix = |f: u8, b: u8| ((u16::from(f) * 55 + u16::from(b) * 45) / 100) as u8;
    Color::Rgb(mix(fg.0, bg.0), mix(fg.1, bg.1), mix(fg.2, bg.2))
}

fn cell_style(cell: &vt100::Cell, theme: &Theme) -> Style {
    let mut fg = map_color(cell.fgcolor(), theme.terminal_fg);
    let mut bg = map_color(cell.bgcolor(), theme.terminal_bg);
    // Terminator, GNOME Terminal and others based on VTE ignore the dim
    // attribute for RGB colors, so the color itself is made fainter. The first
    // 16 colors belong to the user's terminal, which can dim them.
    let own_dim = cell.dim() && !matches!(fg, Color::Indexed(0..=15));
    if own_dim {
        fg = faint(fg, bg);
    }
    if cell.inverse() {
        std::mem::swap(&mut fg, &mut bg);
    }
    let mut style = Style::new().fg(fg).bg(bg);
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.dim() && !own_dim {
        style = style.add_modifier(Modifier::DIM);
    }
    style
}

/// Paint the terminal screen at the current scrollback offset into `area`.
///
/// Column advancement is driven by `unicode_width` (matching ratatui's own
/// buffer diff engine) rather than blindly trusting `vt100::Cell::is_wide()`,
/// which prevents phantom spaces/gaps inside Unicode block art and logos
/// rendered by TUIs like OpenCode and Claude Code.
pub fn render_terminal(buf: &mut Buffer, area: Rect, handle: &TerminalHandle, theme: &Theme) {
    handle.with_screen(|screen| {
        render_screen(buf, area, screen, theme);
    });
}

fn render_screen(buf: &mut Buffer, area: Rect, screen: &vt100::Screen, theme: &Theme) {
    let default_style = Style::new().bg(theme.terminal_bg).fg(theme.terminal_fg);
    buf.set_style(area, default_style);
    for row in 0..area.height {
        let mut skip_next = false;
        for col in 0..area.width {
            let x = area.x + col;
            let y = area.y + row;
            if skip_next {
                skip_next = false;
                let next = &mut buf[(x, y)];
                next.set_symbol(" ");
                next.set_diff_option(CellDiffOption::Skip);
                continue;
            }
            let Some(cell) = screen.cell(row, col) else {
                let target = &mut buf[(x, y)];
                target.set_symbol(" ");
                target.set_style(default_style);
                target.set_diff_option(CellDiffOption::None);
                continue;
            };
            let style = cell_style(cell, theme);
            if cell.is_wide_continuation() {
                // Only happens if vt100 considered the previous cell wide
                // while unicode-width rendered it as width 1; paint a clean
                // space with the cell's style instead of leaving a gap.
                let target = &mut buf[(x, y)];
                target.set_symbol(" ");
                target.set_style(style);
                target.set_diff_option(CellDiffOption::None);
                continue;
            }
            let contents = cell.contents();
            let raw = if contents.is_empty() { " " } else { contents };
            let sym_w = UnicodeWidthStr::width(raw);
            if sym_w == 0 {
                let target = &mut buf[(x, y)];
                target.set_symbol(" ");
                target.set_style(style);
                target.set_diff_option(CellDiffOption::None);
            } else if sym_w >= 2 {
                if col + 1 < area.width {
                    let target = &mut buf[(x, y)];
                    target.set_symbol(raw);
                    target.set_style(style);
                    target.set_diff_option(CellDiffOption::None);
                    let next = &mut buf[(x + 1, y)];
                    next.set_symbol(" ");
                    next.set_style(style);
                    next.set_diff_option(CellDiffOption::Skip);
                    skip_next = true;
                } else {
                    // Wide glyph cannot fit on the final column; avoid
                    // spilling into the right border.
                    let target = &mut buf[(x, y)];
                    target.set_symbol(" ");
                    target.set_style(style);
                    target.set_diff_option(CellDiffOption::None);
                }
            } else {
                let target = &mut buf[(x, y)];
                target.set_symbol(raw);
                target.set_style(style);
                target.set_diff_option(CellDiffOption::None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_unicode_block_logo_and_wide_glyphs_without_gaps() {
        use std::num::NonZeroU16;
        let mut parser =
            vt100::Parser::new(NonZeroU16::new(4).unwrap(), NonZeroU16::new(30).unwrap(), 0);
        // Simulate OpenCode-style block-element logo followed by CJK wide glyph
        parser.process("█▀▀█ █▀▀█ █▀▀ █▀▀▄\r\n日本語OK".as_bytes());
        let area = Rect::new(0, 0, 30, 4);
        let mut buf = Buffer::empty(area);
        render_screen(&mut buf, area, parser.screen(), &Theme::dark());

        let row0: String = (0..18).map(|x| buf[(x, 0)].symbol()).collect();
        assert_eq!(row0, "█▀▀█ █▀▀█ █▀▀ █▀▀▄");
        assert_eq!(buf[(0, 1)].symbol(), "日");
        assert_eq!(buf[(2, 1)].symbol(), "本");
        assert_eq!(buf[(4, 1)].symbol(), "語");
        assert_eq!(buf[(6, 1)].symbol(), "O");
        assert_eq!(buf[(7, 1)].symbol(), "K");
    }

    #[test]
    fn dim_text_is_fainter_in_every_terminal() {
        use std::num::NonZeroU16;
        let size = |n| NonZeroU16::new(n).unwrap();
        let mut parser = vt100::Parser::new(size(1), size(20), 0);
        // Default, RGB, 256-color, palette, on a background, inverse, normal.
        parser.process(
            b"\x1b[2mA\x1b[38;2;200;100;0mB\x1b[38;5;231mC\x1b[31mD\
              \x1b[39;48;2;100;100;100mE\x1b[49;7mF\x1b[0mG",
        );
        let area = Rect::new(0, 0, 20, 1);
        let mut buf = Buffer::empty(area);
        let mut theme = Theme::dark();
        theme.terminal_fg = Color::Rgb(200, 200, 200);
        theme.terminal_bg = Color::Rgb(0, 0, 0);
        render_screen(&mut buf, area, parser.screen(), &theme);
        let gray = |v| Color::Rgb(v, v, v);
        assert_eq!(buf[(0, 0)].fg, gray(110));
        assert_eq!(buf[(1, 0)].fg, Color::Rgb(110, 55, 0));
        assert_eq!(buf[(2, 0)].fg, gray(140));
        assert_eq!(buf[(3, 0)].fg, Color::Indexed(1));
        assert_eq!(buf[(4, 0)].fg, gray(155));
        assert_eq!((buf[(5, 0)].fg, buf[(5, 0)].bg), (gray(0), gray(110)));
        assert_eq!(buf[(6, 0)].fg, gray(200));
        for x in 0..7 {
            let dim = buf[(x, 0)].modifier.contains(Modifier::DIM);
            assert_eq!(dim, x == 3, "cell {x}");
        }
    }
}
