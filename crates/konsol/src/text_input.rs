//! Cursor-aware text input helpers shared by overlays, composers and the ACP
//! prompt box. Cursors are stored as character indices (0..=chars.count()).

use crossterm::event::KeyCode;

pub fn char_count(s: &str) -> usize {
    s.chars().count()
}

pub fn clamp_cursor(s: &str, cursor: usize) -> usize {
    cursor.min(char_count(s))
}

pub fn byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

pub fn move_left(_value: &str, cursor: &mut usize) {
    *cursor = cursor.saturating_sub(1);
}

pub fn move_right(value: &str, cursor: &mut usize) {
    let end = char_count(value);
    *cursor = (*cursor).saturating_add(1).min(end);
}

pub fn move_home(cursor: &mut usize) {
    *cursor = 0;
}

pub fn move_end(value: &str, cursor: &mut usize) {
    *cursor = char_count(value);
}

/// Insert one character at the cursor if the resulting text stays within
/// `max_chars`.
pub fn insert_char(value: &mut String, cursor: &mut usize, c: char, max_chars: usize) {
    *cursor = clamp_cursor(value, *cursor);
    if char_count(value) >= max_chars {
        return;
    }
    let at = byte_index(value, *cursor);
    value.insert(at, c);
    *cursor += 1;
}

/// Insert a pasted string at the cursor, truncating excess characters to
/// respect `max_chars`.
pub fn insert_str(value: &mut String, cursor: &mut usize, text: &str, max_chars: usize) {
    *cursor = clamp_cursor(value, *cursor);
    let room = max_chars.saturating_sub(char_count(value));
    let mut at = byte_index(value, *cursor);
    let mut inserted = 0usize;
    for c in text.chars().take(room) {
        value.insert(at, c);
        at += c.len_utf8();
        inserted += 1;
    }
    *cursor += inserted;
}

pub fn backspace(value: &mut String, cursor: &mut usize) {
    *cursor = clamp_cursor(value, *cursor);
    if *cursor == 0 {
        return;
    }
    let end = byte_index(value, *cursor);
    let start = byte_index(value, *cursor - 1);
    value.replace_range(start..end, "");
    *cursor -= 1;
}

pub fn delete(value: &mut String, cursor: &mut usize) {
    *cursor = clamp_cursor(value, *cursor);
    if *cursor >= char_count(value) {
        return;
    }
    let start = byte_index(value, *cursor);
    let end = byte_index(value, *cursor + 1);
    value.replace_range(start..end, "");
}

/// Apply a pure cursor-navigation key (Left/Right/Home/End/Delete). Returns
/// true when the key was consumed.
pub fn apply_nav(key: KeyCode, value: &mut String, cursor: &mut usize) -> bool {
    match key {
        KeyCode::Left => move_left(value, cursor),
        KeyCode::Right => move_right(value, cursor),
        KeyCode::Home => move_home(cursor),
        KeyCode::End => move_end(value, cursor),
        KeyCode::Delete => delete(value, cursor),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_delete_at_cursor_handles_unicode() {
        let mut value = "héllo".to_string();
        let mut cursor = 5;
        move_left(&value, &mut cursor);
        move_left(&value, &mut cursor);
        insert_char(&mut value, &mut cursor, 'X', 20);
        assert_eq!(value, "hélXlo");
        assert_eq!(cursor, 4);
        backspace(&mut value, &mut cursor);
        assert_eq!(value, "héllo");
        assert_eq!(cursor, 3);
        delete(&mut value, &mut cursor);
        assert_eq!(value, "hélo");
        assert_eq!(cursor, 3);
        move_home(&mut cursor);
        assert_eq!(cursor, 0);
        move_right(&value, &mut cursor);
        assert_eq!(cursor, 1);
        move_end(&value, &mut cursor);
        assert_eq!(cursor, 4);
    }

    #[test]
    fn paste_inserts_at_cursor_and_respects_max() {
        let mut value = "abc".to_string();
        let mut cursor = 1;
        insert_str(&mut value, &mut cursor, "XY", 10);
        assert_eq!(value, "aXYbc");
        assert_eq!(cursor, 3);
        insert_str(&mut value, &mut cursor, "123456", 7);
        assert_eq!(value, "aXY12bc");
        assert_eq!(cursor, 5);
    }

    #[test]
    fn cursor_navigation_keeps_bounds() {
        let value = "ab".to_string();
        let mut cursor = 0;
        move_left(&value, &mut cursor);
        assert_eq!(cursor, 0);
        move_right(&value, &mut cursor);
        move_right(&value, &mut cursor);
        move_right(&value, &mut cursor);
        assert_eq!(cursor, 2);
    }
}
