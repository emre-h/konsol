use unicode_segmentation::UnicodeSegmentation;

use crate::syntax::{self, Kind, Lang, State};
use crate::{TAB, byte_at, column_of};

/// Place in a text: line and byte in it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl Pos {
    pub fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

#[derive(Debug, Clone)]
struct Edit {
    at: Pos,
    old: String,
    new: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Typing,
    Erasing,
    Single,
}

type Selection = (Pos, Option<Pos>);

/// What one undo takes back.
#[derive(Debug, Clone)]
struct Step {
    id: u64,
    group: Group,
    edits: Vec<Edit>,
    before: Selection,
    after: Selection,
}

const MAX_STEPS: usize = 5_000;
/// Longer lines, as in minified files, are not colored.
const MAX_COLORED: usize = 10_000;

#[derive(Debug)]
pub struct Document {
    pub(crate) lines: Vec<String>,
    pub(crate) cursor: Pos,
    pub(crate) anchor: Option<Pos>,
    /// Column that moving up and down tries to keep.
    goal: Option<usize>,
    /// First line and column shown.
    pub top: usize,
    pub left: usize,
    undo: Vec<Step>,
    redo: Vec<Step>,
    last_id: u64,
    saved: u64,
    revision: u64,
    pub(crate) lang: &'static Lang,
    pub(crate) indent: String,
    /// State at the start of each line, as far as it is known.
    states: Vec<State>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Space,
    Word,
    Other,
}

fn class(g: &str) -> Class {
    match g.chars().next() {
        Some(c) if c.is_whitespace() => Class::Space,
        Some(c) if c.is_alphanumeric() || c == '_' => Class::Word,
        _ => Class::Other,
    }
}

/// Position after `text` that starts at `at`.
fn end_of(at: Pos, text: &str) -> Pos {
    match text.rfind('\n') {
        None => Pos::new(at.line, at.col + text.len()),
        Some(i) => Pos::new(at.line + text.matches('\n').count(), text.len() - i - 1),
    }
}

/// How the text is indented, else the habit of the language.
fn detect_indent(lines: &[String], lang: &Lang) -> String {
    let mut tabs = 0;
    let mut steps = [0usize; 9];
    let mut last = 0;
    for line in lines.iter().take(2_000).filter(|l| !l.trim().is_empty()) {
        if line.starts_with('\t') {
            tabs += 1;
            continue;
        }
        let spaces = line.len() - line.trim_start_matches(' ').len();
        if let Some(count) = steps.get_mut(spaces.abs_diff(last)) {
            *count += 1;
        }
        last = spaces;
    }
    let (count, width) =
        [4, 2, 8, 3]
            .map(|w| (steps[w], w))
            .into_iter()
            .fold(
                (0, 0),
                |best, next| if next.0 > best.0 { next } else { best },
            );
    match (tabs, count) {
        (0, 0) => lang.indent.to_string(),
        (t, c) if t > c => "\t".to_string(),
        _ => " ".repeat(width),
    }
}

impl Document {
    /// `name` is the file name, which decides about the language.
    pub fn new(name: &str, text: &str) -> Self {
        let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let lang = syntax::language(name, &lines[0]);
        Self {
            indent: detect_indent(&lines, lang),
            lines,
            cursor: Pos::default(),
            anchor: None,
            goal: None,
            top: 0,
            left: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            last_id: 0,
            saved: 0,
            revision: 0,
            lang,
            states: Vec::new(),
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn cursor(&self) -> Pos {
        self.cursor
    }

    /// Changes with every edit.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn language(&self) -> &'static str {
        self.lang.name
    }

    /// After a rename.
    pub fn set_name(&mut self, name: &str) {
        self.lang = syntax::language(name, &self.lines[0]);
        self.states.clear();
    }

    pub fn indent_label(&self) -> String {
        match self.indent.as_str() {
            "\t" => "Tabs".to_string(),
            spaces => format!("Spaces: {}", spaces.len()),
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.undo.last().map_or(0, |s| s.id) != self.saved
    }

    pub fn mark_saved(&mut self) {
        self.saved = self.undo.last().map_or(0, |s| s.id);
    }

    /// The text differs from the file although nothing can be undone.
    pub fn mark_unsaved(&mut self) {
        self.saved = u64::MAX;
    }

    // ---- Selection and movement ----------------------------------------

    pub fn selection(&self) -> Option<(Pos, Pos)> {
        let anchor = self.anchor.filter(|a| *a != self.cursor)?;
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    pub fn slice(&self, from: Pos, to: Pos) -> String {
        if from.line == to.line {
            return self.lines[from.line][from.col..to.col].to_string();
        }
        let mut out = self.lines[from.line][from.col..].to_string();
        for line in &self.lines[from.line + 1..to.line] {
            out.push('\n');
            out.push_str(line);
        }
        out.push('\n');
        out.push_str(&self.lines[to.line][..to.col]);
        out
    }

    pub fn selected_text(&self) -> Option<String> {
        self.selection().map(|(from, to)| self.slice(from, to))
    }

    /// Nearest valid position.
    pub fn clamp(&self, pos: Pos) -> Pos {
        let line = pos.line.min(self.lines.len() - 1);
        let text = &self.lines[line];
        let mut col = pos.col.min(text.len());
        while !text.is_char_boundary(col) {
            col -= 1;
        }
        Pos { line, col }
    }

    pub fn move_to(&mut self, pos: Pos, select: bool) {
        self.goal = None;
        self.set_cursor(pos, select);
    }

    fn set_cursor(&mut self, pos: Pos, select: bool) {
        if select {
            self.anchor.get_or_insert(self.cursor);
        } else {
            self.anchor = None;
        }
        self.cursor = self.clamp(pos);
    }

    pub fn select(&mut self, from: Pos, to: Pos) {
        self.move_to(from, false);
        self.move_to(to, true);
    }

    pub fn select_none(&mut self) {
        self.anchor = None;
    }

    pub fn end(&self) -> Pos {
        let line = self.lines.len() - 1;
        Pos::new(line, self.lines[line].len())
    }

    pub(crate) fn before(&self, pos: Pos) -> Pos {
        match self.lines[pos.line][..pos.col]
            .grapheme_indices(true)
            .next_back()
        {
            Some((col, _)) => Pos::new(pos.line, col),
            None if pos.line > 0 => Pos::new(pos.line - 1, self.lines[pos.line - 1].len()),
            None => pos,
        }
    }

    pub(crate) fn after(&self, pos: Pos) -> Pos {
        match self.lines[pos.line][pos.col..].graphemes(true).next() {
            Some(g) => Pos::new(pos.line, pos.col + g.len()),
            None if pos.line + 1 < self.lines.len() => Pos::new(pos.line + 1, 0),
            None => pos,
        }
    }

    pub(crate) fn word_before(&self, pos: Pos) -> Pos {
        if pos.col == 0 {
            return self.before(pos);
        }
        let line = &self.lines[pos.line][..pos.col];
        let mut at = pos.col;
        let mut kind = Class::Space;
        for (i, g) in line.grapheme_indices(true).rev() {
            let now = class(g);
            if kind != Class::Space && now != kind {
                break;
            }
            kind = now;
            at = i;
        }
        Pos::new(pos.line, at)
    }

    pub(crate) fn word_after(&self, pos: Pos) -> Pos {
        let line = &self.lines[pos.line][pos.col..];
        if line.is_empty() {
            return self.after(pos);
        }
        let mut at = pos.col;
        let mut kind = Class::Space;
        for g in line.graphemes(true) {
            let now = class(g);
            if kind != Class::Space && now != kind {
                break;
            }
            kind = now;
            at += g.len();
        }
        Pos::new(pos.line, at)
    }

    pub fn left(&mut self, word: bool, select: bool) {
        let to = match self.selection() {
            Some((from, _)) if !select && !word => from,
            _ if word => self.word_before(self.cursor),
            _ => self.before(self.cursor),
        };
        self.move_to(to, select);
    }

    pub fn right(&mut self, word: bool, select: bool) {
        let to = match self.selection() {
            Some((_, to)) if !select && !word => to,
            _ if word => self.word_after(self.cursor),
            _ => self.after(self.cursor),
        };
        self.move_to(to, select);
    }

    /// Move by `rows` lines, downwards if positive.
    pub fn vertical(&mut self, rows: isize, select: bool) {
        let line = &self.lines[self.cursor.line];
        let column = self
            .goal
            .unwrap_or_else(|| column_of(line, self.cursor.col));
        let last = self.lines.len() - 1;
        let target = self.cursor.line.saturating_add_signed(rows);
        let to = if target > last || (rows < 0 && self.cursor.line == 0) {
            // Past the ends like in other editors.
            if rows < 0 { Pos::default() } else { self.end() }
        } else {
            Pos::new(target, byte_at(&self.lines[target], column))
        };
        self.set_cursor(to, select);
        self.goal = Some(column);
    }

    /// First character of the line, then its very start.
    pub fn home(&mut self, select: bool) {
        let line = &self.lines[self.cursor.line];
        let text = line.len() - line.trim_start().len();
        let col = if self.cursor.col == text { 0 } else { text };
        self.move_to(Pos::new(self.cursor.line, col), select);
    }

    pub fn line_end(&mut self, select: bool) {
        let col = self.lines[self.cursor.line].len();
        self.move_to(Pos::new(self.cursor.line, col), select);
    }

    pub fn select_all(&mut self) {
        self.select(Pos::default(), self.end());
    }

    /// The word, or run of other characters, around `pos`.
    pub fn word_at(&self, pos: Pos) -> (Pos, Pos) {
        let line = &self.lines[pos.line];
        let all: Vec<(usize, &str)> = line.grapheme_indices(true).collect();
        if all.is_empty() {
            return (pos, pos);
        }
        let mut at = all.partition_point(|(i, _)| *i < pos.col);
        // At the end of a word, that word is meant.
        let word = |i: usize| all.get(i).is_some_and(|(_, g)| class(g) == Class::Word);
        if at == all.len() || (at > 0 && !word(at) && word(at - 1)) {
            at -= 1;
        }
        let kind = class(all[at].1);
        let same = |(_, g): &&(usize, &str)| class(g) == kind;
        let from = at - all[..at].iter().rev().take_while(same).count();
        let to = at + all[at..].iter().take_while(same).count();
        let end = all.get(to).map_or(line.len(), |(i, _)| *i);
        (Pos::new(pos.line, all[from].0), Pos::new(pos.line, end))
    }

    /// Start of `line` and of the one after it.
    pub fn line_at(&self, line: usize) -> (Pos, Pos) {
        let line = line.min(self.lines.len() - 1);
        let next = Pos::new(line + 1, 0);
        let end = Pos::new(line, self.lines[line].len());
        let last = line + 1 == self.lines.len();
        (Pos::new(line, 0), if last { end } else { next })
    }

    /// Bracket at the cursor and the one that belongs to it.
    pub fn brackets(&self) -> Option<(Pos, Pos)> {
        const LIMIT: usize = 20_000;
        let line = &self.lines[self.cursor.line];
        let here = self.cursor.col;
        let next = line[here..].chars().next().map(|c| (here, c));
        let prev = line[..here].chars().next_back();
        let prev = prev.map(|c| (here - c.len_utf8(), c));
        let of = |c: char| "()[]{}".find(c).map(|i| (i / 2, i % 2 == 0));
        let (at, c, (_, forward)) = [next, prev]
            .into_iter()
            .flatten()
            .find_map(|(i, c)| of(c).map(|kind| (i, c, kind)))?;
        let kind = of(c)?.0;
        let start = Pos::new(self.cursor.line, at);
        let mut depth = 0;
        let mut seen = 0;
        let mut visit = |line: usize, i: usize, c: char| {
            seen += 1;
            if let Some((k, open)) = of(c)
                && k == kind
            {
                depth += if open == forward { 1 } else { -1 };
                if depth == 0 {
                    return Some(Some(Pos::new(line, i)));
                }
            }
            (seen > LIMIT).then_some(None)
        };
        if forward {
            for (n, text) in self.lines.iter().enumerate().skip(start.line) {
                let skip = if n == start.line { at } else { 0 };
                for (i, c) in text[skip..].char_indices() {
                    if let Some(found) = visit(n, skip + i, c) {
                        return found.map(|p| (start, p));
                    }
                }
            }
        } else {
            for n in (0..=start.line).rev() {
                let text = &self.lines[n];
                let end = if n == start.line { at + 1 } else { text.len() };
                for (i, c) in text[..end].char_indices().rev() {
                    if let Some(found) = visit(n, i, c) {
                        return found.map(|p| (start, p));
                    }
                }
            }
        }
        None
    }

    /// Scroll so that the cursor is visible.
    pub fn reveal(&mut self, height: usize, width: usize) {
        let (height, width) = (height.max(1), width.max(1));
        let line = self.cursor.line;
        let far = line + height < self.top || line >= self.top + 2 * height;
        if far {
            self.top = line.saturating_sub(height / 2);
        } else if line < self.top {
            self.top = line;
        } else if line >= self.top + height {
            self.top = line + 1 - height;
        }
        let column = column_of(&self.lines[line], self.cursor.col);
        let margin = TAB.min(width / 4);
        if column < self.left + margin {
            self.left = column.saturating_sub(margin);
        } else if column + margin >= self.left + width {
            self.left = column + margin + 1 - width;
        }
        // Do not stay scrolled when the whole start fits.
        if column + margin < width {
            self.left = 0;
        }
    }

    // ---- Changes --------------------------------------------------------

    fn apply(&mut self, from: Pos, to: Pos, text: &str) -> Pos {
        self.revision += 1;
        self.states.truncate(from.line + 1);
        if from.line == to.line && !text.contains('\n') {
            self.lines[from.line].replace_range(from.col..to.col, text);
        } else {
            let mut joined = self.lines[from.line][..from.col].to_string();
            joined.push_str(text);
            joined.push_str(&self.lines[to.line][to.col..]);
            let new = joined.split('\n').map(str::to_string);
            self.lines.splice(from.line..=to.line, new);
        }
        end_of(from, text)
    }

    /// Record a new undo step, or continue the last one.
    pub(crate) fn begin(&mut self, group: Group) {
        self.redo.clear();
        self.goal = None;
        let before = (self.cursor, self.anchor);
        let joins = group != Group::Single
            && self.selection().is_none()
            && self.undo.last().is_some_and(|s| {
                s.group == group && s.after.0 == self.cursor && s.id != self.saved
            });
        if joins {
            return;
        }
        self.last_id += 1;
        self.undo.push(Step {
            id: self.last_id,
            group,
            edits: Vec::new(),
            before,
            after: before,
        });
        if self.undo.len() > MAX_STEPS {
            self.undo.remove(0);
        }
    }

    /// Replace a part of the text within a step.
    pub(crate) fn change(&mut self, from: Pos, to: Pos, text: &str) -> Pos {
        let old = self.slice(from, to);
        let end = self.apply(from, to, text);
        if let Some(step) = self.undo.last_mut() {
            step.edits.push(Edit {
                at: from,
                old,
                new: text.to_string(),
            });
        }
        end
    }

    pub(crate) fn finish(&mut self, cursor: Pos, anchor: Option<Pos>) {
        self.cursor = self.clamp(cursor);
        self.anchor = anchor.map(|a| self.clamp(a));
        let after = (self.cursor, self.anchor);
        if let Some(step) = self.undo.last_mut() {
            step.after = after;
        }
        if self.undo.last().is_some_and(|s| s.edits.is_empty()) {
            self.undo.pop();
        }
    }

    /// Let later edits join the last step as if it was of this group.
    pub(crate) fn regroup(&mut self, group: Group) {
        if let Some(step) = self.undo.last_mut() {
            step.group = group;
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(step) = self.undo.pop() else {
            return false;
        };
        for edit in step.edits.iter().rev() {
            self.apply(edit.at, end_of(edit.at, &edit.new), &edit.old);
        }
        (self.cursor, self.anchor) = step.before;
        self.goal = None;
        self.redo.push(step);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(step) = self.redo.pop() else {
            return false;
        };
        for edit in &step.edits {
            self.apply(edit.at, end_of(edit.at, &edit.old), &edit.new);
        }
        (self.cursor, self.anchor) = step.after;
        self.goal = None;
        self.undo.push(step);
        true
    }

    /// Take over a text that was changed elsewhere. Only the lines that differ
    /// are touched, so the cursor stays where it was.
    pub fn replace_text(&mut self, text: &str) {
        let new: Vec<&str> = text.split('\n').collect();
        let same = |(a, b): &(&String, &&str)| a == *b;
        let head = self.lines.iter().zip(&new).take_while(same).count();
        if head == self.lines.len() && head == new.len() {
            return;
        }
        let rest = self.lines.len().min(new.len()) - head;
        let pairs = self.lines.iter().rev().zip(new.iter().rev());
        let tail = pairs.take(rest).take_while(same).count();
        let (old_end, new_end) = (self.lines.len() - tail, new.len() - tail);
        let mut cursor = self.cursor;
        if cursor.line >= old_end {
            cursor.line = cursor.line + new_end - old_end;
        }
        self.begin(Group::Single);
        let middle = new[head..new_end].join("\n");
        if head == old_end {
            // Only new lines.
            if head < self.lines.len() {
                let at = Pos::new(head, 0);
                self.change(at, at, &(middle + "\n"));
            } else {
                let at = self.end();
                self.change(at, at, &format!("\n{middle}"));
            }
        } else if head == new_end {
            // Only removed lines.
            if old_end < self.lines.len() {
                self.change(Pos::new(head, 0), Pos::new(old_end, 0), "");
            } else {
                let from = Pos::new(head - 1, self.lines[head - 1].len());
                self.change(from, self.end(), "");
            }
        } else {
            let to = Pos::new(old_end - 1, self.lines[old_end - 1].len());
            self.change(Pos::new(head, 0), to, &middle);
        }
        self.finish(cursor, None);
    }

    // ---- Colors ----------------------------------------------------------

    /// Work out what the lines before `end` need to be colored.
    pub fn prepare(&mut self, end: usize) {
        if self.states.is_empty() {
            self.states.push(State::default());
        }
        let end = end.min(self.lines.len());
        while self.states.len() < end {
            let i = self.states.len() - 1;
            let state = self.states[i];
            let next = if self.lines[i].len() > MAX_COLORED {
                state
            } else {
                syntax::scan(self.lang, &self.lines[i], state, |_, _| {})
            };
            self.states.push(next);
        }
    }

    /// Colored parts of a line as (end, kind), in order and without gaps.
    pub fn colors(&self, line: usize) -> Vec<(usize, Kind)> {
        let text = &self.lines[line];
        let Some(state) = self.states.get(line).filter(|_| text.len() <= MAX_COLORED) else {
            return vec![(text.len(), Kind::Text)];
        };
        let mut out: Vec<(usize, Kind)> = Vec::new();
        syntax::scan(self.lang, text, *state, |end, kind| match out.last_mut() {
            Some(last) if last.1 == kind => last.0 = end,
            _ => out.push((end, kind)),
        });
        out
    }
}
