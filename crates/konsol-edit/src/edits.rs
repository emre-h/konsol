//! What the keys of the editor change.

use crate::document::{Document, Group, Pos};

const PAIRS: [(char, char); 3] = [('(', ')'), ('[', ']'), ('{', '}')];

fn closer(c: char) -> Option<char> {
    PAIRS.iter().find(|p| p.0 == c).map(|p| p.1)
}

fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

impl Document {
    fn next_char(&self, pos: Pos) -> Option<char> {
        self.lines[pos.line][pos.col..].chars().next()
    }

    fn prev_char(&self, pos: Pos) -> Option<char> {
        self.lines[pos.line][..pos.col].chars().next_back()
    }

    fn is_quote(&self, c: char) -> bool {
        // In prose an apostrophe is not a quote.
        matches!(c, '"' | '`') || (c == '\'' && !self.lang.prose && !self.lang.apostrophes)
    }

    /// Replace the selection, as pasting does.
    pub fn insert(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.begin(Group::Single);
        let (from, to) = self.selection().unwrap_or((self.cursor, self.cursor));
        let end = self.change(from, to, &text);
        self.finish(end, None);
    }

    /// Put whole lines above the line of the cursor.
    pub fn insert_lines(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n");
        self.begin(Group::Single);
        let at = Pos::new(self.cursor.line, 0);
        let end = self.change(at, at, &text);
        self.finish(Pos::new(end.line, self.cursor.col), None);
    }

    /// A typed character: closes brackets and wraps the selection.
    pub fn type_char(&mut self, c: char) {
        let close = closer(c).or_else(|| self.is_quote(c).then_some(c));
        if let (Some((from, to)), Some(close)) = (self.selection(), close) {
            let text = self.slice(from, to);
            self.begin(Group::Single);
            let end = self.change(from, to, &format!("{c}{text}{close}"));
            let start = Pos::new(from.line, from.col + c.len_utf8());
            self.finish(Pos::new(end.line, end.col - close.len_utf8()), Some(start));
            return;
        }
        let next = self.next_char(self.cursor);
        let prev = self.prev_char(self.cursor);
        let closes = PAIRS.iter().any(|p| p.1 == c) || self.is_quote(c);
        if self.selection().is_none() && closes && next == Some(c) {
            self.right(false, false);
            return;
        }
        // A new word is undone separately.
        let new_word = !c.is_whitespace() && prev.is_some_and(char::is_whitespace);
        self.begin(if new_word {
            Group::Single
        } else {
            Group::Typing
        });
        let (from, to) = self.selection().unwrap_or((self.cursor, self.cursor));
        let mut end = self.change(from, to, c.encode_utf8(&mut [0; 4]));
        let room = next.is_none_or(|n| n.is_whitespace() || ")]},;:".contains(n));
        let quote_fits = !self.is_quote(c)
            || prev.is_none_or(|p| !p.is_alphanumeric() && p != c && p != '\\' && p != '_');
        if let Some(close) = close.filter(|_| room && quote_fits) {
            self.change(end, end, close.encode_utf8(&mut [0; 4]));
        } else if "}])".contains(c) {
            end = self.outdent_closer(end);
        }
        self.finish(end, None);
        self.regroup(Group::Typing);
    }

    /// A closing bracket at the start of a line goes back one level.
    fn outdent_closer(&mut self, end: Pos) -> Pos {
        let line = &self.lines[end.line];
        let blank = indent_of(line).len();
        if blank == 0 || blank + 1 != end.col {
            return end;
        }
        let cursor = std::mem::replace(&mut self.cursor, end);
        let open = self.brackets().map(|(_, open)| open);
        self.cursor = cursor;
        let Some(open) = open.filter(|o| o.line < end.line) else {
            return end;
        };
        let wanted = indent_of(&self.lines[open.line]).to_string();
        let from = Pos::new(end.line, 0);
        self.change(from, Pos::new(end.line, blank), &wanted);
        Pos::new(end.line, wanted.len() + 1)
    }

    pub fn newline(&mut self) {
        let (from, to) = self.selection().unwrap_or((self.cursor, self.cursor));
        let line = &self.lines[from.line];
        let indent = indent_of(&line[..from.col]).to_string();
        let last = line[..from.col].trim_end().chars().next_back();
        let opens = last.is_some_and(|c| closer(c).is_some() || (c == ':' && self.lang.colon));
        self.begin(Group::Single);
        let mut text = format!("\n{indent}");
        if opens {
            text.push_str(&self.indent);
        }
        let next = self.next_char(to);
        let end = self.change(from, to, &text);
        if opens && next.is_some() && last.and_then(closer) == next {
            self.change(end, end, &format!("\n{indent}"));
        }
        self.finish(end, None);
    }

    /// New line below (or above) without splitting this one.
    pub fn open_line(&mut self, above: bool) {
        let line = self.cursor.line;
        let indent = indent_of(&self.lines[line]).to_string();
        self.begin(Group::Single);
        if above {
            let at = Pos::new(line, 0);
            self.change(at, at, &format!("{indent}\n"));
            self.finish(Pos::new(line, indent.len()), None);
        } else {
            let at = Pos::new(line, self.lines[line].len());
            let end = self.change(at, at, &format!("\n{indent}"));
            self.finish(end, None);
        }
    }

    pub fn backspace(&mut self, word: bool) {
        if self.delete_selection() {
            return;
        }
        let at = self.cursor;
        let mut from = if word {
            self.word_before(at)
        } else {
            self.before(at)
        };
        let mut to = at;
        let before = &self.lines[at.line][..at.col];
        let width = self.indent.len();
        if !word && at.col > 0 && self.indent != "\t" && before.bytes().all(|b| b == b' ') {
            // One level of indentation at once.
            from.col = (at.col - 1) / width * width;
        }
        if let (Some(prev), Some(next)) = (self.prev_char(at), self.next_char(at))
            && !word
            && (closer(prev) == Some(next) || (prev == next && self.is_quote(prev)))
        {
            to = self.after(at);
        }
        self.erase(from, to);
    }

    pub fn delete(&mut self, word: bool) {
        if self.delete_selection() {
            return;
        }
        let to = if word {
            self.word_after(self.cursor)
        } else {
            self.after(self.cursor)
        };
        self.erase(self.cursor, to);
    }

    fn erase(&mut self, from: Pos, to: Pos) {
        if from != to {
            self.begin(Group::Erasing);
            self.change(from, to, "");
            self.finish(from, None);
        }
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((from, to)) = self.selection() else {
            return false;
        };
        self.begin(Group::Single);
        self.change(from, to, "");
        self.finish(from, None);
        true
    }

    /// First and last line that the selection touches.
    fn touched(&self) -> (usize, usize) {
        match self.selection() {
            Some((from, to)) if to.col == 0 && to.line > from.line => (from.line, to.line - 1),
            Some((from, to)) => (from.line, to.line),
            None => (self.cursor.line, self.cursor.line),
        }
    }

    pub fn delete_lines(&mut self) {
        let (first, last) = self.touched();
        let col = self.cursor.col;
        self.begin(Group::Single);
        if last + 1 < self.lines.len() {
            self.change(Pos::new(first, 0), Pos::new(last + 1, 0), "");
        } else if first > 0 {
            let from = Pos::new(first - 1, self.lines[first - 1].len());
            self.change(from, self.end(), "");
        } else {
            self.change(Pos::default(), self.end(), "");
        }
        self.finish(Pos::new(first, col), None);
    }

    pub fn move_lines(&mut self, up: bool) {
        let (first, last) = self.touched();
        if (up && first == 0) || (!up && last + 1 == self.lines.len()) {
            return;
        }
        let block = self.lines[first..=last].join("\n");
        let (cursor, anchor) = (self.cursor, self.anchor);
        self.begin(Group::Single);
        let shift = |p: Pos| {
            let line = if up { p.line - 1 } else { p.line + 1 };
            Pos::new(line, p.col)
        };
        if up {
            let other = self.lines[first - 1].clone();
            let to = Pos::new(last, self.lines[last].len());
            self.change(Pos::new(first - 1, 0), to, &format!("{block}\n{other}"));
        } else {
            let other = self.lines[last + 1].clone();
            let to = Pos::new(last + 1, other.len());
            self.change(Pos::new(first, 0), to, &format!("{other}\n{block}"));
        }
        self.finish(shift(cursor), anchor.map(shift));
    }

    pub fn copy_lines(&mut self, up: bool) {
        let (first, last) = self.touched();
        let block = self.lines[first..=last].join("\n");
        let (cursor, anchor) = (self.cursor, self.anchor);
        self.begin(Group::Single);
        let at = Pos::new(last, self.lines[last].len());
        self.change(at, at, &format!("\n{block}"));
        let down = if up { 0 } else { last + 1 - first };
        let shift = |p: Pos| Pos::new(p.line + down, p.col);
        self.finish(shift(cursor), anchor.map(shift));
    }

    /// Change every touched line; `edit` returns (bytes removed at, new text).
    fn each_line(&mut self, edit: impl Fn(&str) -> Option<(usize, usize, String)>) {
        let (first, last) = self.touched();
        let (mut cursor, mut anchor) = (self.cursor, self.anchor);
        self.begin(Group::Single);
        for n in first..=last {
            let Some((at, removed, new)) = edit(&self.lines[n]) else {
                continue;
            };
            self.change(Pos::new(n, at), Pos::new(n, at + removed), &new);
            let shift = |p: &mut Pos| {
                if p.line == n && p.col >= at && (p.col > 0 || first == last) {
                    p.col = (p.col.max(at + removed) - removed + new.len()).max(at);
                }
            };
            shift(&mut cursor);
            anchor.iter_mut().for_each(shift);
        }
        self.finish(cursor, anchor);
    }

    pub fn tab(&mut self) {
        if self.selection().is_some_and(|(a, b)| a.line != b.line) {
            let indent = self.indent.clone();
            self.each_line(|line| (!line.is_empty()).then(|| (0, 0, indent.clone())));
            return;
        }
        if self.indent == "\t" {
            self.insert("\t");
        } else {
            let line = &self.lines[self.cursor.line];
            let column = crate::column_of(line, self.cursor.col);
            let width = self.indent.len();
            self.insert(&" ".repeat(width - column % width));
        }
    }

    pub fn outdent(&mut self) {
        let width = self.indent.len().max(1);
        self.each_line(|line| {
            let remove = if line.starts_with('\t') {
                1
            } else {
                let spaces = line.len() - line.trim_start_matches(' ').len();
                spaces.min(width)
            };
            (remove > 0).then(|| (0, remove, String::new()))
        });
    }

    /// Comment the touched lines out, or back in if all of them are.
    pub fn toggle_comment(&mut self) -> bool {
        let (open, close) = self.lang.comment;
        if open.is_empty() {
            return false;
        }
        let (first, last) = self.touched();
        let used: Vec<&String> = self.lines[first..=last]
            .iter()
            .filter(|l| !l.trim().is_empty())
            .collect();
        let on = !used.is_empty() && used.iter().all(|l| l.trim_start().starts_with(open));
        let column = used.iter().map(|l| indent_of(l).len()).min().unwrap_or(0);
        if on {
            self.each_line(|line| {
                let at = indent_of(line).len();
                let rest = line[at..].strip_prefix(open)?;
                let space = usize::from(rest.starts_with(' '));
                Some((at, open.len() + space, String::new()))
            });
        } else {
            self.each_line(|line| {
                (!line.trim().is_empty()).then(|| (column, 0, format!("{open} ")))
            });
        }
        if !close.is_empty() {
            let (cursor, anchor) = (self.cursor, self.anchor);
            for n in first..=last {
                let line = &self.lines[n];
                let end = line.trim_end().len();
                if on && let Some(rest) = line[..end].strip_suffix(close) {
                    let from = rest.trim_end().len();
                    self.change(Pos::new(n, from), Pos::new(n, end), "");
                } else if !on && end > 0 {
                    let at = Pos::new(n, end);
                    self.change(at, at, &format!(" {close}"));
                }
            }
            self.finish(cursor, anchor);
        }
        true
    }

    /// Replace several parts at once; they must be in order.
    pub fn replace_all(&mut self, parts: &[(Pos, Pos, String)]) {
        let cursor = self.cursor;
        self.begin(Group::Single);
        for (from, to, text) in parts.iter().rev() {
            self.change(*from, *to, text);
        }
        self.finish(cursor, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str, text: &str, line: usize, col: usize) -> Document {
        let mut doc = Document::new(name, text);
        doc.move_to(Pos::new(line, col), false);
        doc
    }

    fn typed(doc: &mut Document, text: &str) {
        for c in text.chars() {
            if c == '\n' {
                doc.newline();
            } else {
                doc.type_char(c);
            }
        }
    }

    #[test]
    fn typing_closes_brackets_and_keeps_the_indentation() {
        let mut d = doc("a.rs", "", 0, 0);
        typed(&mut d, "fn main() {\nlet a = \"x\";");
        assert_eq!(d.text(), "fn main() {\n    let a = \"x\";\n}");
        d.line_end(false);
        typed(&mut d, "\n");
        assert_eq!(d.cursor(), Pos::new(2, 4));
        // The closing bracket goes back to the level of its partner.
        let mut d = doc("a.rs", "if a {\n    b\n    ", 2, 4);
        typed(&mut d, "}");
        assert_eq!(d.text(), "if a {\n    b\n}");
        let mut d = doc("a.md", "don", 0, 3);
        typed(&mut d, "'t (it)");
        assert_eq!(d.text(), "don't (it)");
        let mut d = doc("a.py", "if x:", 0, 5);
        typed(&mut d, "\ny");
        assert_eq!(d.text(), "if x:\n    y");
        d.backspace(false);
        d.backspace(false);
        assert_eq!((d.text().as_str(), d.cursor()), ("if x:\n", Pos::new(1, 0)));
    }

    #[test]
    fn a_selection_is_wrapped_and_replaced() {
        let mut d = doc("a.rs", "one two", 0, 0);
        d.select(Pos::new(0, 4), Pos::new(0, 7));
        d.type_char('(');
        assert_eq!(d.text(), "one (two)");
        assert_eq!(d.selected_text().as_deref(), Some("two"));
        d.type_char('x');
        assert_eq!(d.text(), "one (x)");
        d.backspace(false);
        d.backspace(false);
        assert_eq!(d.text(), "one ");
    }

    #[test]
    fn undo_goes_back_word_by_word_and_to_the_saved_text() {
        let mut d = doc("a.txt", "", 0, 0);
        typed(&mut d, "one two");
        assert!(d.is_dirty());
        assert!(d.undo());
        assert_eq!(d.text(), "one ");
        d.mark_saved();
        assert!(!d.is_dirty());
        typed(&mut d, "x");
        assert!(d.is_dirty());
        d.undo();
        assert!(!d.is_dirty());
        d.undo();
        assert_eq!(d.text(), "");
        assert!(d.is_dirty() && !d.undo());
        assert!(d.redo() && d.redo() && !d.redo());
        assert_eq!(d.text(), "one x");
    }

    #[test]
    fn lines_are_moved_copied_deleted_and_indented() {
        let mut d = doc("a.rs", "a\nb\nc", 1, 1);
        d.move_lines(true);
        assert_eq!((d.text().as_str(), d.cursor()), ("b\na\nc", Pos::new(0, 1)));
        d.move_lines(true);
        d.move_lines(false);
        d.move_lines(false);
        d.move_lines(false);
        assert_eq!((d.text().as_str(), d.cursor()), ("a\nc\nb", Pos::new(2, 1)));
        d.copy_lines(false);
        assert_eq!(
            (d.text().as_str(), d.cursor()),
            ("a\nc\nb\nb", Pos::new(3, 1))
        );
        d.delete_lines();
        d.delete_lines();
        assert_eq!(d.text(), "a\nc");
        d.select_all();
        d.tab();
        assert_eq!(d.text(), "    a\n    c");
        d.outdent();
        d.outdent();
        assert_eq!(d.text(), "a\nc");
        while d.undo() {}
        assert_eq!(d.text(), "a\nb\nc");
        d.select_all();
        d.delete_lines();
        assert_eq!(d.text(), "");
    }

    #[test]
    fn comments_are_switched_on_and_off() {
        for (name, start, on) in [
            ("a.rs", "    a\n\n  b", "  //   a\n\n  // b"),
            ("a.py", "x\ny", "# x\n# y"),
            ("a.html", "<b>\n<i>", "<!-- <b> -->\n<!-- <i> -->"),
        ] {
            let mut d = doc(name, start, 0, 0);
            d.select_all();
            assert!(d.toggle_comment());
            assert_eq!(d.text(), on);
            assert!(d.toggle_comment());
            assert_eq!(d.text(), start);
            d.undo();
            assert_eq!(d.text(), on);
            d.undo();
            assert_eq!(d.text(), start);
        }
        assert!(!doc("a.txt", "a", 0, 0).toggle_comment());
    }

    #[test]
    fn moving_respects_words_wide_characters_and_columns() {
        let mut d = doc("a.txt", "héllo wörld 日本 👨‍👩‍👧x\n\tab\n", 0, 0);
        d.right(true, false);
        assert_eq!(d.cursor().col, "héllo".len());
        d.right(true, true);
        assert_eq!(d.selected_text().as_deref(), Some(" wörld"));
        d.line_end(false);
        d.left(false, false);
        d.left(false, true);
        assert_eq!(d.selected_text().as_deref(), Some("👨‍👩‍👧"));
        d.backspace(false);
        assert_eq!(d.lines()[0], "héllo wörld 日本 x");
        d.move_to(Pos::new(0, 1), false);
        d.vertical(1, false);
        assert_eq!(d.cursor(), Pos::new(1, 0));
        d.vertical(-1, false);
        assert_eq!(d.cursor(), Pos::new(0, 1));
        d.vertical(9, false);
        assert_eq!(d.cursor(), d.end());
        assert_eq!(crate::column_of("\tab", 2), 5);
        assert_eq!(crate::byte_at("a日b", 2), 4);
        assert_eq!(crate::byte_at("a日b", 1), 1);
        let d = doc("a.txt", "foo_bar(baz)", 0, 0);
        assert_eq!(d.word_at(Pos::new(0, 7)), (Pos::new(0, 0), Pos::new(0, 7)));
        assert_eq!(d.word_at(Pos::new(0, 9)), (Pos::new(0, 8), Pos::new(0, 11)));
        assert_eq!(doc("a", "", 0, 0).word_at(Pos::default()).1, Pos::default());
    }

    #[test]
    fn text_changed_elsewhere_keeps_the_cursor() {
        let old = "a\nb\nc\nd";
        for new in [
            "x\na\nb\nc\nd",
            "a\nb\nc",
            "a\nd",
            "",
            "a\nb\nc\nd\ne\nf",
            "b\nc\nd",
            "a\nB\nc\nd",
            "a\nb\nc\nd\n",
            "d\nc",
            old,
            "a\nb\nb\nc\nd",
        ] {
            let mut d = doc("a.txt", old, 2, 1);
            d.replace_text(new);
            assert_eq!(d.text(), new);
            if new == "x\na\nb\nc\nd" {
                assert_eq!(d.cursor(), Pos::new(3, 1));
            }
            while d.undo() {}
            assert_eq!(d.text(), old);
        }
    }

    #[test]
    fn partner_brackets_are_found() {
        let d = doc("a.rs", "f(a, (b)\n) x", 0, 1);
        assert_eq!(d.brackets(), Some((Pos::new(0, 1), Pos::new(1, 0))));
        let d = doc("a.rs", "f(a, (b)\n) x", 1, 1);
        assert_eq!(d.brackets(), Some((Pos::new(1, 0), Pos::new(0, 1))));
        assert_eq!(doc("a.rs", "f(a", 0, 1).brackets(), None);
    }

    /// Any order of edits can be taken back and repeated.
    #[test]
    fn random_edits_can_be_undone() {
        let start = "fn a() {\n\tb(\"ç\");\n\n    // 日本\n}\n";
        let mut d = doc("a.rs", start, 0, 0);
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..4_000 {
            let select = next(3) == 0;
            match next(24) {
                0 => d.left(next(2) == 0, select),
                1 => d.right(next(2) == 0, select),
                2 => d.vertical(-(next(4) as isize), select),
                3 => d.vertical(next(4) as isize, select),
                4 => d.home(select),
                5 => d.line_end(select),
                6 => d.newline(),
                7 => d.backspace(next(2) == 0),
                8 => d.delete(next(2) == 0),
                9 => d.tab(),
                10 => d.outdent(),
                11 => d.move_lines(next(2) == 0),
                12 => d.copy_lines(next(2) == 0),
                13 => d.delete_lines(),
                14 => drop(d.toggle_comment()),
                15 => d.insert("é\nx\r\ny"),
                16 => d.insert_lines("line\n"),
                17 => d.open_line(next(2) == 0),
                18 => drop(d.undo()),
                19 => drop(d.redo()),
                n => d.type_char(['(', '}', '"', 'ş', ' '][(n - 20) as usize]),
            }
            assert_eq!(d.cursor(), d.clamp(d.cursor()));
            d.prepare(usize::MAX);
            let line = d.cursor().line;
            assert_eq!(
                d.colors(line).last().map_or(0, |c| c.0),
                d.lines()[line].len()
            );
        }
        while d.redo() {}
        let end = d.text();
        while d.undo() {}
        assert_eq!(d.text(), start);
        while d.redo() {}
        assert_eq!(d.text(), end);
    }
}
