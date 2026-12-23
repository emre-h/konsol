//! Draws the editor: open files, search bar and colored text.

use konsol_edit::{Document, Kind, Pos, byte_at, cell_width, column_of};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use unicode_segmentation::UnicodeSegmentation;

use crate::model::UiHits;
use crate::text::{ellipsize, str_width};
use crate::theme::Theme;

pub struct EditorTab<'a> {
    pub name: &'a str,
    pub dirty: bool,
    pub active: bool,
    /// Gives way to the next file that is only looked at.
    pub preview: bool,
}

pub struct EditorField<'a> {
    pub text: &'a str,
    pub cursor: usize,
    pub active: bool,
}

pub struct EditorFind<'a> {
    pub query: EditorField<'a>,
    pub replace: Option<EditorField<'a>>,
    pub case: bool,
    pub regex: bool,
    pub status: String,
    pub failed: bool,
}

pub struct EditorView<'a> {
    pub tabs: Vec<EditorTab<'a>>,
    pub doc: &'a Document,
    pub find: Option<EditorFind<'a>>,
    /// Matches in the order of the text and the chosen one.
    pub matches: &'a [(Pos, Pos)],
    pub chosen: Option<usize>,
    /// Shown above the text, with the names of its buttons.
    pub notice: Option<&'a str>,
}

/// Width of the line numbers.
pub fn gutter_width(lines: usize) -> u16 {
    (lines.max(1).ilog10() as u16 + 1).max(3) + 2
}

fn color(kind: Kind, theme: &Theme) -> Style {
    let style = Style::new();
    match kind {
        Kind::Text => style.fg(theme.terminal_fg),
        Kind::Comment => style.fg(theme.dim).add_modifier(Modifier::ITALIC),
        Kind::String => style.fg(theme.success),
        Kind::Number | Kind::Constant => style.fg(theme.warning),
        Kind::Keyword => style.fg(theme.purple),
        Kind::Type => style.fg(theme.info),
        Kind::Function => style.fg(Color::Rgb(122, 162, 247)),
        Kind::Property => style.fg(Color::Rgb(115, 218, 202)),
        Kind::Heading => style.fg(theme.accent).add_modifier(Modifier::BOLD),
        Kind::Strong => style.fg(theme.bright).add_modifier(Modifier::BOLD),
    }
}

/// Write `text` at `x` and return the column after it.
fn put(buf: &mut Buffer, area: Rect, x: u16, text: &str, style: Style) -> u16 {
    let room = area.right().saturating_sub(x);
    buf.set_stringn(x, area.y, text, room.into(), style).0
}

fn draw_tabs(
    buf: &mut Buffer,
    area: Rect,
    view: &EditorView<'_>,
    hits: &mut UiHits,
    theme: &Theme,
) {
    buf.set_style(area, Style::new().bg(theme.surface).fg(theme.muted));
    let labels: Vec<String> = view
        .tabs
        .iter()
        .map(|t| format!(" {} ", ellipsize(t.name, 28)))
        .collect();
    let width = |i: usize| str_width(&labels[i]) + 2;
    let active = view.tabs.iter().position(|t| t.active).unwrap_or(0);
    // Leave out the first ones if the active one would not fit.
    let mut first = 0;
    while first < active && (first..=active).map(width).sum::<usize>() > area.width.into() {
        first += 1;
    }
    let mut x = area.x;
    for (i, tab) in view.tabs.iter().enumerate().skip(first) {
        if usize::from(area.right().saturating_sub(x)) < width(i).min(8) {
            break;
        }
        let start = x;
        let mut style = Style::new().fg(theme.muted).bg(theme.surface);
        if tab.active {
            style = Style::new().fg(theme.bright).bg(theme.terminal_bg);
        }
        if tab.preview {
            style = style.add_modifier(Modifier::ITALIC);
        }
        x = put(buf, area, x, &labels[i], style);
        let (mark, mark_style) = if tab.dirty {
            ("● ", style.fg(theme.warning))
        } else {
            ("× ", style.fg(theme.muted))
        };
        let close = x;
        x = put(
            buf,
            area,
            x,
            mark,
            mark_style.remove_modifier(Modifier::ITALIC),
        );
        hits.center_hits.push((
            Rect::new(close, area.y, x - close, 1),
            format!("@ed:close:{i}"),
        ));
        hits.center_hits.push((
            Rect::new(start, area.y, close - start, 1),
            format!("@ed:tab:{i}"),
        ));
    }
}

fn field(
    buf: &mut Buffer,
    area: Rect,
    label: &str,
    name: &str,
    field: &EditorField<'_>,
    hits: &mut UiHits,
    theme: &Theme,
) -> (u16, Option<Position>) {
    let x = put(buf, area, area.x, label, Style::new().fg(theme.muted));
    let width = (area.width / 2)
        .clamp(8, 44)
        .min(area.right().saturating_sub(x));
    let rect = Rect::new(x, area.y, width, 1);
    buf.set_style(rect, Style::new().bg(theme.terminal_bg).fg(theme.bright));
    hits.center_hits.push((rect, format!("@ed:{name}")));
    let before: String = field.text.chars().take(field.cursor).collect();
    // Keep the cursor in the field.
    let left = (str_width(&before) + 1).saturating_sub(width.into());
    let shown = &field.text[byte_at(field.text, left)..];
    buf.set_stringn(x, area.y, shown, width.into(), Style::new());
    let cursor = field.active.then(|| {
        let at = (str_width(&before) - left) as u16;
        Position::new(x + at.min(width.saturating_sub(1)), area.y)
    });
    (x + width + 1, cursor)
}

fn button(
    buf: &mut Buffer,
    area: Rect,
    x: u16,
    (label, token): (&str, &str),
    on: bool,
    hits: &mut UiHits,
    theme: &Theme,
) -> u16 {
    let style = if on {
        Style::new().bg(theme.accent).fg(theme.terminal_bg)
    } else {
        Style::new().bg(theme.surface_alt).fg(theme.text)
    };
    let end = put(buf, area, x, label, style);
    if end > x {
        hits.center_hits
            .push((Rect::new(x, area.y, end - x, 1), token.to_string()));
    }
    (end + 1).min(area.right())
}

/// Returns the place of the text cursor if it is in the bar.
fn draw_find(
    buf: &mut Buffer,
    area: Rect,
    find: &EditorFind<'_>,
    hits: &mut UiHits,
    theme: &Theme,
) -> Option<Position> {
    buf.set_style(area, Style::new().bg(theme.surface).fg(theme.text));
    let row = |y: u16| Rect::new(area.x, area.y + y, area.width, 1);
    let line = row(0);
    let (mut x, mut cursor) = field(buf, line, " Find     ", "find", &find.query, hits, theme);
    for (label, token, on) in [
        (" Aa ", "@ed:case", find.case),
        (" .* ", "@ed:regex", find.regex),
        (" ↑ ", "@ed:prev", false),
        (" ↓ ", "@ed:next", false),
        (" × ", "@ed:unfind", false),
    ] {
        x = button(buf, line, x, (label, token), on, hits, theme);
    }
    let tone = if find.failed {
        theme.danger
    } else {
        theme.muted
    };
    put(buf, line, x, &find.status, Style::new().fg(tone));
    if let Some(replace) = find.replace.as_ref().filter(|_| area.height > 1) {
        let line = row(1);
        let (x, at) = field(buf, line, " Replace  ", "replace", replace, hits, theme);
        cursor = cursor.or(at);
        let x = button(buf, line, x, (" Replace ", "@ed:one"), false, hits, theme);
        button(buf, line, x, (" All ", "@ed:all"), false, hits, theme);
    }
    cursor
}

/// Draw everything inside of the border `rect`.
pub fn render_editor(
    frame: &mut Frame,
    rect: Rect,
    inner: Rect,
    view: &EditorView<'_>,
    focused: bool,
    hits: &mut UiHits,
    theme: &Theme,
) {
    let mut area = inner;
    let mut take = |rows: u16| {
        let rows = rows.min(area.height);
        let part = Rect::new(area.x, area.y, area.width, rows);
        area.y += rows;
        area.height -= rows;
        part
    };
    let buf = frame.buffer_mut();
    draw_tabs(buf, take(1), view, hits, theme);
    let mut cursor = None;
    if let Some(find) = &view.find {
        let rows = 1 + u16::from(find.replace.is_some());
        let part = take(rows);
        if part.height > 0 {
            cursor = draw_find(buf, part, find, hits, theme);
        }
    }
    if let Some(notice) = view.notice {
        let part = take(1);
        if part.height > 0 {
            buf.set_style(part, Style::new().bg(theme.surface_alt));
            let style = Style::new().fg(theme.warning).add_modifier(Modifier::BOLD);
            let x = put(buf, part, part.x, &format!(" {notice} "), style) + 1;
            let x = button(buf, part, x, (" Reload ", "@ed:reload"), false, hits, theme);
            button(
                buf,
                part,
                x,
                (" Overwrite ", "@ed:overwrite"),
                false,
                hits,
                theme,
            );
        }
    }
    let doc = view.doc;
    let gutter = gutter_width(doc.lines().len()).min(area.width / 2);
    let text = Rect::new(area.x + gutter, area.y, area.width - gutter, area.height);
    hits.editor_text = Some(text);
    hits.editor_gutter = Some(Rect::new(area.x, area.y, gutter, area.height));
    if text.width == 0 || text.height == 0 {
        return;
    }
    draw_text(buf, area, text, view, theme);
    draw_bar(buf, rect, text, doc, hits, theme);
    if cursor.is_none()
        && view
            .find
            .as_ref()
            .is_none_or(|f| !f.query.active && !f.replace.as_ref().is_some_and(|r| r.active))
    {
        let at = doc.cursor();
        let column = column_of(&doc.lines()[at.line], at.col);
        let seen = |v: usize, from: usize, len: u16| {
            v.checked_sub(from)
                .filter(|d| *d < len.into())
                .map(|d| d as u16)
        };
        if let (Some(dy), Some(dx)) = (
            seen(at.line, doc.top, text.height),
            seen(column, doc.left, text.width),
        ) {
            cursor = Some(Position::new(text.x + dx, text.y + dy));
        }
    }
    if let Some(cursor) = cursor.filter(|_| focused) {
        frame.set_cursor_position(cursor);
    }
}

fn draw_text(buf: &mut Buffer, area: Rect, text: Rect, view: &EditorView<'_>, theme: &Theme) {
    let doc = view.doc;
    let selection = doc.selection();
    let brackets = doc.brackets().filter(|_| selection.is_none());
    let here = doc.cursor().line;
    for dy in 0..area.height {
        let n = doc.top + usize::from(dy);
        let Some(line) = doc.lines().get(n) else {
            break;
        };
        let y = area.y + dy;
        let current = n == here;
        let bg = if current && selection.is_none() {
            theme.surface
        } else {
            theme.terminal_bg
        };
        buf.set_style(Rect::new(area.x, y, area.width, 1), Style::new().bg(bg));
        let number = format!("{:>1$} ", n + 1, usize::from(text.x - area.x - 1));
        let tone = if current { theme.bright } else { theme.dim };
        let numbers = Rect::new(area.x, y, text.x - area.x, 1);
        put(buf, numbers, area.x, &number, Style::new().fg(tone));

        let colors = doc.colors(n);
        let from = view.matches.partition_point(|m| m.0.line < n);
        let found = view.matches[from..]
            .iter()
            .take_while(|m| m.0.line == n)
            .enumerate()
            .map(|(i, m)| (m.0.col, m.1.col, view.chosen == Some(from + i)));
        let found: Vec<_> = found.collect();
        let mut part = 0;
        let mut column = 0;
        let right = doc.left + usize::from(text.width);
        for (i, g) in line.grapheme_indices(true) {
            let width = cell_width(g, column);
            let start = column;
            column += width;
            if column <= doc.left || width == 0 {
                continue;
            }
            if start >= right {
                break;
            }
            while colors.get(part).is_some_and(|c| c.0 <= i) {
                part += 1;
            }
            let pos = Pos::new(n, i);
            let mut style = color(colors.get(part).map_or(Kind::Text, |c| c.1), theme);
            if let Some(m) = found.iter().find(|m| m.0 <= i && i < m.1) {
                style = if m.2 {
                    Style::new().bg(theme.warning).fg(theme.terminal_bg)
                } else {
                    style.bg(theme.accent_soft).fg(theme.bright)
                };
            } else if brackets.is_some_and(|(a, b)| a == pos || b == pos) {
                style = style.bg(theme.selection_bg).fg(theme.bright);
            }
            if selection.is_some_and(|(a, b)| a <= pos && pos < b) {
                style = style.bg(theme.selection_bg);
            }
            // Parts of a tab or a wide character may be cut off.
            let whole = start >= doc.left && column <= right && !g.starts_with('\t');
            if whole {
                let shown = if g.chars().all(char::is_control) {
                    "·"
                } else {
                    g
                };
                buf.set_stringn(text.x + (start - doc.left) as u16, y, shown, width, style);
            } else {
                for c in start.max(doc.left)..column.min(right) {
                    let cell = &mut buf[(text.x + (c - doc.left) as u16, y)];
                    cell.set_symbol(" ").set_style(style);
                }
            }
        }
        // Show that the line break is selected.
        let end = Pos::new(n, line.len());
        if selection.is_some_and(|(a, b)| a <= end && end < b)
            && (doc.left..right).contains(&column)
        {
            let cell = &mut buf[(text.x + (column - doc.left) as u16, y)];
            cell.set_style(Style::new().bg(theme.selection_bg));
        }
    }
}

/// Scroll bar on the right border.
fn draw_bar(
    buf: &mut Buffer,
    rect: Rect,
    text: Rect,
    doc: &Document,
    hits: &mut UiHits,
    theme: &Theme,
) {
    let height = usize::from(text.height);
    let lines = doc.lines().len();
    if lines <= height || rect.width == 0 {
        return;
    }
    let bar = Rect::new(rect.right() - 1, text.y, 1, text.height);
    let size = (height * height / lines).max(1);
    let last = lines - 1;
    let at = doc.top.min(last) * (height - size) / last.max(1);
    for i in at..at + size {
        let cell = &mut buf[(bar.x, bar.y + i as u16)];
        cell.set_symbol("┃")
            .set_style(Style::new().fg(theme.accent));
    }
    hits.editor_bar = Some(bar);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn view(doc: &Document) -> EditorView<'_> {
        EditorView {
            tabs: vec![EditorTab {
                name: "a.rs",
                dirty: true,
                active: true,
                preview: false,
            }],
            doc,
            find: None,
            matches: &[],
            chosen: None,
            notice: None,
        }
    }

    #[test]
    fn text_is_cut_and_marked_in_the_right_cells() {
        let theme = Theme::dark();
        let mut doc = Document::new("a.rs", "let 日本 = 1;\n\tx\nlast");
        doc.prepare(9);
        doc.select(Pos::new(0, 4), Pos::new(1, 1));
        doc.left = 5;
        let mut hits = UiHits::default();
        let mut draw = |doc: &Document| {
            let mut terminal = Terminal::new(TestBackend::new(24, 6)).unwrap();
            terminal
                .draw(|f| {
                    let all = Rect::new(0, 0, 24, 6);
                    let inner = Rect::new(1, 1, 22, 4);
                    render_editor(f, all, inner, &view(doc), true, &mut hits, &theme);
                })
                .unwrap();
            let buf = terminal.backend().buffer().clone();
            let row = |y: u16| (0..24).map(|x| buf[(x, y)].symbol()).collect::<String>();
            (row(1), row(2), buf.clone())
        };
        let (tabs, first, buf) = draw(&doc);
        assert!(tabs.starts_with("  a.rs ● "), "{tabs}");
        // The left half of the first wide character is scrolled away.
        assert!(first.starts_with("    1  本  = 1;"), "{first:?}");
        assert_eq!(buf[(6, 2)].bg, theme.selection_bg);
        doc.left = 0;
        let (_, first, buf) = draw(&doc);
        assert!(first.contains("let 日 本  = 1;"), "{first:?}");
        assert_eq!(buf[(6, 2)].fg, theme.purple);
        assert_eq!(hits.editor_text, Some(Rect::new(6, 2, 17, 3)));
    }
}
