//! Small identifier and text helpers shared across crates.

use std::path::PathBuf;

/// Validate a user supplied identifier (widget id, action id, ...).
pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
}

/// Turn an arbitrary title into a git-branch friendly slug.
pub fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.len() > 40 {
        out.truncate(40);
        while out.ends_with('-') {
            out.pop();
        }
    }
    if out.is_empty() {
        out.push_str("task");
    }
    out
}

/// Expand a leading `~` to the current user's home directory.
pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" || path.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        if path.len() > 2 {
            return home.join(&path[2..]);
        }
        return home;
    }
    PathBuf::from(path)
}

/// Shorten a path for display by replacing the home directory with `~`.
pub fn display_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if let Ok(rest) = path.strip_prefix(&home) {
            if rest.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rest.display());
        }
    }
    raw.into_owned()
}

/// Truncate a single line of text to `max` characters, appending an ellipsis.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_branch_safe() {
        assert_eq!(slugify("Fix Login Bug!!"), "fix-login-bug");
        assert_eq!(slugify("  "), "task");
        assert_eq!(slugify("Çok Özel Şey"), "ok-zel-ey");
        assert!(slugify(&"a".repeat(100)).len() <= 40);
    }

    #[test]
    fn ids_are_restricted() {
        assert!(is_valid_id("my-widget_1"));
        assert!(!is_valid_id("has space"));
        assert!(!is_valid_id(""));
        assert!(!is_valid_id("slash/no"));
    }

    #[test]
    fn truncation_adds_ellipsis() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello", 4), "hel…");
        assert_eq!(truncate_chars("hello", 0), "");
    }
}
