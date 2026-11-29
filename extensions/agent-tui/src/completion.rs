//! `@path` completion for the prompt line.
//!
//! Lists one directory level at a time, bounded and filtered: directories first,
//! hidden entries only when the user already typed a dot, and build/vendor
//! directories never.

use std::path::Path;

use crate::attach::SKIP_DIRS;

/// Maximum number of candidates offered at once.
pub const LIMIT: usize = 20;

/// Completion candidates for the text typed after `@`.
///
/// `typed` is what follows the `@`, for example `""`, `"app/"` or `"src/ma"`.
#[must_use]
pub fn candidates(root: &Path, typed: &str) -> Vec<String> {
    let (parent, prefix) = match typed.rfind('/') {
        Some(index) => typed.split_at(index + 1),
        None => ("", typed),
    };
    let directory = if parent.is_empty() {
        root.to_path_buf()
    } else {
        root.join(parent.trim_end_matches('/'))
    };
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return Vec::new();
    };

    let show_hidden = prefix.starts_with('.');
    let needle = prefix.to_lowercase();
    let mut matches = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_dir && SKIP_DIRS.contains(&name.as_str()) {
                return None;
            }
            if name.starts_with('.') && !show_hidden {
                return None;
            }
            let lower = name.to_lowercase();
            if !needle.is_empty() && !lower.starts_with(&needle) && !lower.contains(&needle) {
                return None;
            }
            let path = if is_dir {
                format!("{parent}{name}/")
            } else {
                format!("{parent}{name}")
            };
            // Directories first, then a case-insensitive name order.
            Some((!is_dir, lower, path))
        })
        .collect::<Vec<_>>();
    matches.sort();
    matches
        .into_iter()
        .map(|(_, _, path)| path)
        .take(LIMIT)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "own-harness-complete-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("app/src")).expect("mkdir");
        std::fs::create_dir_all(dir.join("target")).expect("mkdir");
        std::fs::write(dir.join("Cargo.toml"), "").expect("write");
        std::fs::write(dir.join("README.md"), "").expect("write");
        std::fs::write(dir.join("app/Cargo.toml"), "").expect("write");
        std::fs::write(dir.join("app/src/main.rs"), "").expect("write");
        std::fs::write(dir.join(".hidden"), "").expect("write");
        dir
    }

    #[test]
    fn top_level_lists_directories_first() {
        let dir = temp_dir("top");
        let items = candidates(&dir, "");
        assert_eq!(
            items,
            vec![
                "app/".to_string(),
                "Cargo.toml".to_string(),
                "README.md".to_string()
            ],
            "directories first, ignored dirs skipped, hidden files hidden"
        );
    }

    #[test]
    fn prefix_filters_case_insensitively() {
        let dir = temp_dir("prefix");
        assert_eq!(candidates(&dir, "cargo"), vec!["Cargo.toml".to_string()]);
        assert_eq!(candidates(&dir, "CaR"), vec!["Cargo.toml".to_string()]);
    }

    #[test]
    fn a_trailing_slash_lists_the_next_level() {
        let dir = temp_dir("nested");
        let items = candidates(&dir, "app/");
        assert_eq!(
            items,
            vec!["app/src/".to_string(), "app/Cargo.toml".to_string()]
        );
        assert_eq!(candidates(&dir, "app/src/"), vec!["app/src/main.rs"]);
    }

    #[test]
    fn unknown_directories_yield_nothing() {
        let dir = temp_dir("unknown");
        assert!(candidates(&dir, "nope/").is_empty());
    }

    #[test]
    fn hidden_entries_appear_when_the_prefix_starts_with_a_dot() {
        let dir = temp_dir("hidden");
        assert!(
            candidates(&dir, "")
                .iter()
                .all(|item| !item.starts_with('.'))
        );
        assert_eq!(candidates(&dir, ".h"), vec![".hidden".to_string()]);
    }

    #[test]
    fn results_are_bounded() {
        let dir = temp_dir("bounded");
        for index in 0..40 {
            std::fs::write(dir.join(format!("file-{index:02}.txt")), "").expect("write");
        }
        assert_eq!(candidates(&dir, "file").len(), LIMIT);
    }
}
