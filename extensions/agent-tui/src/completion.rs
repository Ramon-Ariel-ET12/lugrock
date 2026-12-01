//! Completion for the prompt line: `@path` references and slash commands.
//!
//! Paths list one directory level at a time, bounded and filtered: directories
//! first, hidden entries only when the user already typed a dot, and
//! build/vendor directories never. Commands list every command whose name
//! matches what was typed after the slash, with its description as a hint.

use std::path::Path;

use crate::attach::SKIP_DIRS;
use crate::command;

/// Maximum number of candidates offered at once.
pub const LIMIT: usize = 20;

/// One completion candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Text inserted when accepted (`app/`, `Cargo.toml`, `/reload`).
    pub value: String,
    /// Dimmed help text shown beside the value, when there is one.
    pub hint: Option<String>,
}

impl Candidate {
    /// A path candidate: no hint.
    #[must_use]
    pub fn path(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            hint: None,
        }
    }

    /// A command candidate with its description.
    #[must_use]
    pub fn command(value: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            hint: Some(hint.into()),
        }
    }
}

/// Command candidates for the text typed after `/`.
///
/// Every command is offered when nothing is typed yet, so a lone `/` opens the
/// list; matching is case-insensitive and prefers a name that starts with the
/// typed prefix.
#[must_use]
pub fn command_candidates(typed: &str) -> Vec<Candidate> {
    let needle = typed.to_lowercase();
    let mut matches = command::COMMANDS
        .iter()
        .filter_map(|(name, description)| {
            let lower = name.to_lowercase();
            let body = lower.trim_start_matches('/');
            if !needle.is_empty() && !body.starts_with(&needle) && !lower.contains(&needle) {
                return None;
            }
            Some((!body.starts_with(&needle), lower, (*name, *description)))
        })
        .collect::<Vec<_>>();
    matches.sort();
    matches
        .into_iter()
        .map(|(_, _, (name, description))| Candidate::command(name, description))
        .collect()
}

/// Completion candidates for the text typed after `@`.
///
/// `typed` is what follows the `@`, for example `""`, `"app/"` or `"src/ma"`.
#[must_use]
pub fn candidates(root: &Path, typed: &str) -> Vec<Candidate> {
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
        .map(|(_, _, path)| Candidate::path(path))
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

    /// The candidate values, for concise assertions.
    fn values(items: &[Candidate]) -> Vec<&str> {
        items.iter().map(|item| item.value.as_str()).collect()
    }

    #[test]
    fn top_level_lists_directories_first() {
        let dir = temp_dir("top");
        let items = candidates(&dir, "");
        assert_eq!(
            values(&items),
            vec!["app/", "Cargo.toml", "README.md"],
            "directories first, ignored dirs skipped, hidden files hidden"
        );
        assert!(
            items.iter().all(|item| item.hint.is_none()),
            "paths carry no hint"
        );
    }

    #[test]
    fn prefix_filters_case_insensitively() {
        let dir = temp_dir("prefix");
        assert_eq!(values(&candidates(&dir, "cargo")), vec!["Cargo.toml"]);
        assert_eq!(values(&candidates(&dir, "CaR")), vec!["Cargo.toml"]);
    }

    #[test]
    fn a_trailing_slash_lists_the_next_level() {
        let dir = temp_dir("nested");
        assert_eq!(
            values(&candidates(&dir, "app/")),
            vec!["app/src/", "app/Cargo.toml"]
        );
        assert_eq!(
            values(&candidates(&dir, "app/src/")),
            vec!["app/src/main.rs"]
        );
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
                .all(|item| !item.value.starts_with('.'))
        );
        assert_eq!(values(&candidates(&dir, ".h")), vec![".hidden"]);
    }

    #[test]
    fn a_bare_slash_offers_every_command_with_its_description() {
        let items = command_candidates("");
        assert_eq!(
            values(&items),
            vec![
                "/help",
                "/quit",
                "/reload",
                "/skill:<name>",
                "/skills",
                "/tools"
            ],
            "every command, in name order"
        );
        let reload = items
            .iter()
            .find(|item| item.value == "/reload")
            .expect("reload");
        assert!(
            reload
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("lifecycle")),
            "the description is the hint: {reload:?}"
        );
    }

    #[test]
    fn skill_commands_are_offered_but_not_prefix_matched_by_accident() {
        assert_eq!(
            values(&command_candidates("skill")),
            vec!["/skill:<name>", "/skills"]
        );
        assert_eq!(values(&command_candidates("skills")), vec!["/skills"]);
    }

    #[test]
    fn command_prefixes_filter_and_prefer_a_prefix_match() {
        assert_eq!(
            values(&command_candidates("re")),
            vec!["/reload"],
            "prefix match"
        );
        assert_eq!(
            values(&command_candidates("o")),
            vec!["/reload", "/tools"],
            "a substring match still shows, after prefix matches"
        );
        assert!(command_candidates("zzz").is_empty());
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
