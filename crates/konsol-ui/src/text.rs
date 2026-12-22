//! Width-aware text wrapping. Panels pre-wrap their content so that line
//! indices stay stable for mouse hit-testing.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn str_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Ellipsize to at most `width` display columns.
pub fn ellipsize(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if str_width(text) <= width {
        return text.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > width - 1 {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// The part of `line` between display columns `from` and `to` (inclusive). A
/// wide glyph is included when any of its columns is.
pub fn slice_columns(line: &str, from: usize, to: usize) -> &str {
    let (mut start, mut end) = (None, 0);
    let mut col = 0;
    let mut joined = false;
    let mut chars = line.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        let mut width = if joined { 0 } else { ch.width().unwrap_or(0) };
        joined = ch == '\u{200D}';
        // An emoji variation selector makes the glyph two columns wide.
        if width == 1 && chars.peek().is_some_and(|(_, next)| *next == '\u{FE0F}') {
            width = 2;
        }
        let selected = if width == 0 {
            start.is_some() && end == i
        } else {
            col <= to && col + width > from
        };
        if selected {
            start.get_or_insert(i);
            end = i + ch.len_utf8();
        }
        col += width;
    }
    start.map_or("", |start| &line[start..end])
}

/// Truncate and pad with spaces to exactly `width` display columns.
pub fn fit(text: &str, width: usize) -> String {
    let mut out = ellipsize(text, width);
    let w = str_width(&out);
    if w < width {
        out.push_str(&" ".repeat(width - w));
    }
    out
}

/// Wrap plain text to `width` columns. Honors explicit newlines. Tabs are
/// expanded to four spaces.
pub fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw in text.replace('\t', "    ").split('\n') {
        let spans = [(raw.to_string(), Style::default())];
        for line in wrap_styled(&spans, width) {
            out.push(line.into_iter().map(|(s, _)| s).collect::<String>());
        }
    }
    out
}

/// Split styled spans into style-preserving words.
fn tokenize(spans: &[(String, Style)]) -> Vec<Vec<(String, Style)>> {
    let mut words: Vec<Vec<(String, Style)>> = Vec::new();
    let mut current: Vec<(String, Style)> = Vec::new();
    let push_char = |cur: &mut Vec<(String, Style)>, ch: char, style: Style| {
        if let Some((text, last_style)) = cur.last_mut()
            && *last_style == style
        {
            text.push(ch);
            return;
        }
        cur.push((ch.to_string(), style));
    };
    for (text, style) in spans {
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            } else {
                push_char(&mut current, ch, *style);
            }
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn word_width(word: &[(String, Style)]) -> usize {
    word.iter().map(|(s, _)| str_width(s)).sum()
}

fn append_spans(dst: &mut Vec<(String, Style)>, src: Vec<(String, Style)>) {
    for (text, style) in src {
        if let Some((last_text, last_style)) = dst.last_mut()
            && *last_style == style
        {
            last_text.push_str(&text);
            continue;
        }
        dst.push((text, style));
    }
}

/// Hard-split an over-wide word into chunks that each fit in `width` columns.
fn hard_split(word: &[(String, Style)], width: usize) -> Vec<Vec<(String, Style)>> {
    let mut chunks: Vec<Vec<(String, Style)>> = Vec::new();
    let mut current: Vec<(String, Style)> = Vec::new();
    let mut used = 0usize;
    for (text, style) in word {
        for ch in text.chars() {
            let w = ch.width().unwrap_or(0);
            if used + w > width && !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                used = 0;
            }
            if let Some((last_text, last_style)) = current.last_mut() {
                if *last_style == *style {
                    last_text.push(ch);
                } else {
                    current.push((ch.to_string(), *style));
                }
            } else {
                current.push((ch.to_string(), *style));
            }
            used += w;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Greedy word wrap over styled spans. Words keep their styles and adjacent
/// words are separated by a single unstyled space.
pub fn wrap_styled(spans: &[(String, Style)], width: usize) -> Vec<Vec<(String, Style)>> {
    if width == 0 {
        return Vec::new();
    }
    let words = tokenize(spans);
    if words.is_empty() {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<(String, Style)>> = Vec::new();
    let mut line: Vec<(String, Style)> = Vec::new();
    let mut line_w = 0usize;

    for word in words {
        let w = word_width(&word);
        if line_w > 0 && line_w + 1 + w <= width {
            line.push((" ".to_string(), Style::default()));
            append_spans(&mut line, word);
            line_w += 1 + w;
            continue;
        }
        if line_w > 0 {
            lines.push(std::mem::take(&mut line));
            line_w = 0;
        }
        if w <= width {
            append_spans(&mut line, word);
            line_w = w;
        } else {
            let chunks = hard_split(&word, width);
            let last_idx = chunks.len().saturating_sub(1);
            for (i, chunk) in chunks.into_iter().enumerate() {
                if i == last_idx {
                    line_w = word_width(&chunk);
                    append_spans(&mut line, chunk);
                } else {
                    lines.push(chunk);
                }
            }
        }
    }
    if line_w > 0 || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Convert styled spans into a ratatui `Line`.
pub fn to_line(spans: Vec<(String, Style)>) -> Line<'static> {
    Line::from(
        spans
            .into_iter()
            .map(|(text, style)| Span::styled(text, style))
            .collect::<Vec<_>>(),
    )
}

/// Plain single-style line.
pub fn plain_line(text: impl Into<String>, style: Style) -> Line<'static> {
    Line::from(Span::styled(text.into(), style))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_plain_text_on_words() {
        let lines = wrap_plain("the quick brown fox jumps", 10);
        assert_eq!(lines, vec!["the quick", "brown fox", "jumps"]);
    }

    #[test]
    fn hard_splits_long_words() {
        let lines = wrap_plain("abcdefghijklmnop", 6);
        assert_eq!(lines, vec!["abcdef", "ghijkl", "mnop"]);
    }

    #[test]
    fn honors_explicit_newlines_and_blank_lines() {
        let lines = wrap_plain("a\n\nb", 20);
        assert_eq!(lines, vec!["a", "", "b"]);
    }

    #[test]
    fn preserves_styles_across_wrap() {
        let bold = Style::new().add_modifier(ratatui::style::Modifier::BOLD);
        let spans = vec![
            ("hello ".to_string(), Style::default()),
            ("bold world".to_string(), bold),
        ];
        let lines = wrap_styled(&spans, 10);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0][0].0, "hello");
        // the bold span stays bold, including the wrapped word
        assert_eq!(lines[0][2].0, "bold");
        assert_eq!(lines[0][2].1, bold);
        assert_eq!(lines[1][0].0, "world");
        assert_eq!(lines[1][0].1, bold);
    }

    #[test]
    fn ellipsize_and_fit() {
        assert_eq!(ellipsize("hello world", 8), "hello w…");
        assert_eq!(fit("hi", 5), "hi   ");
    }

    #[test]
    fn handles_wide_characters() {
        let lines = wrap_plain("你好世界", 4);
        assert_eq!(lines, vec!["你好", "世界"]);
    }

    #[test]
    fn slices_by_display_column() {
        assert_eq!(slice_columns("hello", 1, 3), "ell");
        assert_eq!(slice_columns("hello", 3, 99), "lo");
        assert_eq!(slice_columns("hi", 5, 9), "");
        // 世 spans columns 1-2 and is taken whole from either half.
        assert_eq!(slice_columns("a世b", 2, 3), "世b");
        assert_eq!(slice_columns("⚙️x", 2, 2), "x");
        assert_eq!(slice_columns("👨‍👩‍👧x", 0, 0), "👨‍👩‍👧");
        assert_eq!(slice_columns("e\u{301}x", 0, 0), "e\u{301}");
    }
}
