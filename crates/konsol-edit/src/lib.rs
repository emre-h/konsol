//! The text of Konsol's editor: lines, cursor, selection, undo and syntax
//! colors. Knows nothing about files or the screen.

mod document;
mod edits;
pub mod syntax;

pub use document::{Document, Pos};
pub use syntax::Kind;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Columns between tab stops.
pub const TAB: usize = 4;

/// Columns that the grapheme takes when it starts in column `at`.
pub fn cell_width(grapheme: &str, at: usize) -> usize {
    match grapheme {
        "\t" => TAB - at % TAB,
        g if g.chars().all(char::is_control) => 1,
        g => UnicodeWidthStr::width(g),
    }
}

/// Column in which the byte `at` of `line` is shown.
pub fn column_of(line: &str, at: usize) -> usize {
    let before = &line[..at];
    if before.is_ascii() && !before.contains('\t') {
        return before.len();
    }
    let add = |col, g| col + cell_width(g, col);
    before.graphemes(true).fold(0, add)
}

/// Byte of `line` that is closest to the column.
pub fn byte_at(line: &str, column: usize) -> usize {
    let mut col = 0;
    for (i, g) in line.grapheme_indices(true) {
        let width = cell_width(g, col);
        if col + width > column {
            // The right half of a wide one is closer to its end.
            let past = width > 1 && column - col > (width - 1) / 2;
            return if past { i + g.len() } else { i };
        }
        col += width;
    }
    line.len()
}
