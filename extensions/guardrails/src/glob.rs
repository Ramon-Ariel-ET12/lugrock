//! Path globs used by the rule engine and the sensitive-file floor.
//!
//! The syntax is deliberately small and predictable:
//!
//! * `*` matches any run of characters inside one path component,
//! * `?` matches one character inside a component,
//! * `**` matches zero or more whole components,
//! * everything else is literal.
//!
//! A relative pattern is resolved against the workspace before matching (see
//! [`crate::config`]), so `src/**` means "under the workspace".
//!
//! Matching is done on path components, never on a concatenated string, so `*`
//! can never cross a `/` and `..` is normalized away before a rule sees it. That
//! is what stops `src/*` from matching `src/../../etc/passwd`.

use std::path::Path;

/// True when `pattern` matches `path`.
#[must_use]
pub fn matches(pattern: &str, path: &Path) -> bool {
    matches_text(pattern, &path.to_string_lossy())
}

/// True when `pattern` matches `text`.
#[must_use]
pub fn matches_text(pattern: &str, text: &str) -> bool {
    let pattern = pattern.trim_end_matches('/');
    let text = text.trim_end_matches('/');
    let pattern: Vec<&str> = pattern.split('/').collect();
    let text: Vec<&str> = text.split('/').collect();
    matches_components(&pattern, &text)
}

fn matches_components(pattern: &[&str], text: &[&str]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((&"**", rest)) => {
            // `**` matches zero or more components; try every split. The slice is
            // short (a path has few components), so this stays cheap.
            (0..=text.len()).any(|skip| matches_components(rest, &text[skip..]))
        }
        Some((segment, rest)) => text.split_first().is_some_and(|(first, remaining)| {
            matches_segment(segment, first) && matches_components(rest, remaining)
        }),
    }
}

fn matches_segment(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, path: &str) -> bool {
        matches_text(pattern, path)
    }

    #[test]
    fn a_star_stays_inside_one_component() {
        assert!(m("/work/src/*.rs", "/work/src/main.rs"));
        assert!(!m("/work/src/*.rs", "/work/src/deep/main.rs"));
        assert!(!m("/work/src/*", "/work/src/../../etc/passwd"));
        assert!(
            m("*.env", ".env"),
            "a bare basename pattern matches a basename"
        );
    }

    #[test]
    fn a_double_star_crosses_components() {
        assert!(m("/home/u/.ssh/**", "/home/u/.ssh/id_rsa"));
        assert!(m("/home/u/.ssh/**", "/home/u/.ssh"), "zero components");
        assert!(m("**/.env", "/a/b/c/.env"));
        assert!(m("**/*.pem", "/x/y.pem"));
        assert!(!m("**/.env", "/a/b/c/.env.local"));
        assert!(m("/**", "/"), "every absolute path is under the root");
    }

    #[test]
    fn question_marks_and_literals_behave() {
        assert!(m("/tmp/ab?", "/tmp/abc"));
        assert!(!m("/tmp/ab?", "/tmp/abcd"));
        assert!(m("/tmp/[a]", "/tmp/[a]"), "brackets are literal");
        assert!(!m("/tmp/[a]", "/tmp/a"));
        assert!(m("/tmp/a.b", "/tmp/a.b"), "dots are literal");
    }

    #[test]
    fn trailing_slashes_are_ignored() {
        assert!(m("/tmp/x/", "/tmp/x"));
        assert!(m("/tmp/**/", "/tmp/a/b/"));
    }

    #[test]
    fn the_matcher_does_not_normalize_dot_segments() {
        // `..` and `.` are resolved by the caller before a rule sees the path, so
        // a pattern can never be tricked into matching a path that climbs out of
        // the tree it names.
        assert!(!m("/etc/*", "/etc/../root/x"));
        assert!(!m("/etc/*", "/etc/./x"));
    }
}
