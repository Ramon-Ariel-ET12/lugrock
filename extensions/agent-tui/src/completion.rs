//! Completion for the prompt line: `@path` references and slash commands.
//!
//! Paths list one directory level at a time, bounded and filtered: directories
//! first, hidden entries only when the user already typed a dot, and
//! build/vendor directories never. Commands list every command whose name
//! matches what was typed after the slash, with its description as a hint.

use std::path::Path;

use crate::attach::SKIP_DIRS;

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
/// The list comes from the runtime: every command a registered extension (or the
/// harness itself) provides, matched case-insensitively with prefix matches
/// first. Installed skills are offered beside them as `/skill:<name>`; the
/// interface never spells a command out on its own.
#[must_use]
pub fn command_candidates(
    typed: &str,
    commands: &[harness_api::CommandDescriptor],
    skills: &[harness_api::SkillState],
) -> Vec<Candidate> {
    let needle = typed.to_lowercase();
    // `Some(true)` for a prefix match, `Some(false)` for a substring match.
    let matches = |value: &str| -> Option<bool> {
        let lower = value.to_lowercase();
        let body = lower.trim_start_matches('/');
        if needle.is_empty() || body.starts_with(&needle) {
            Some(true)
        } else if lower.contains(&needle) {
            Some(false)
        } else {
            None
        }
    };

    // Commands keep the budget: a long skill list must not push `/help` or
    // `/quit` out of the menu.
    let mut candidates = commands
        .iter()
        .filter_map(|command| {
            let value = format!("/{}", command.name);
            matches(&value).map(|prefix| (prefix, value, command.summary.clone()))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|a, b| (!a.0, &a.1).cmp(&(!b.0, &b.1)));
    let mut out = candidates
        .into_iter()
        .map(|(_, value, summary)| Candidate::command(value, summary))
        .collect::<Vec<_>>();

    let mut skill_candidates = skills
        .iter()
        .filter(|skill| skill.user_invocable)
        .filter_map(|skill| {
            let value = format!("/skill:{}", skill.name);
            let hint = skill
                .description
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            matches(&value).map(|prefix| (prefix, value, hint))
        })
        .collect::<Vec<_>>();
    skill_candidates.sort_by(|a, b| (!a.0, &a.1).cmp(&(!b.0, &b.1)));
    let room = LIMIT.saturating_sub(out.len());
    out.extend(
        skill_candidates
            .into_iter()
            .take(room)
            .map(|(_, value, hint)| Candidate::command(value, hint)),
    );
    out
}

/// Words a command accepts after its name, taken from its argument hint.
///
/// A hint such as `[search|info|update|remove] <name>` offers those four words;
/// a command that describes no alternatives offers nothing, which is the right
/// default (the user types a name).
#[must_use]
pub fn argument_candidates(typed: &str, hint: Option<&str>) -> Vec<Candidate> {
    let Some(hint) = hint else {
        return Vec::new();
    };
    let Some(start) = hint.find('[') else {
        return Vec::new();
    };
    let Some(end) = hint[start..].find(']').map(|end| start + end) else {
        return Vec::new();
    };
    let needle = typed.to_lowercase();
    hint[start + 1..end]
        .split('|')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .filter(|word| word.to_lowercase().starts_with(&needle))
        .map(|word| Candidate::command(word.to_string(), "argument"))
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

    /// The built-in descriptors, as the runtime would hand them over.
    fn commands() -> Vec<harness_api::CommandDescriptor> {
        use harness_api::CommandDescriptor;
        vec![
            CommandDescriptor::new(
                "reload",
                "re-run the extension lifecycle (shutdown, initialize, register)",
            ),
            CommandDescriptor::new("tools", "list the tools the model can call"),
            CommandDescriptor::new(
                "skills",
                "list skills; search, info, update, remove, or a name to install",
            )
            .with_alias("skill")
            .with_argument_hint("[search|info|update|remove] <name>"),
            CommandDescriptor::new("context", "write what is sent to the model"),
            CommandDescriptor::new("help", "show this list"),
            CommandDescriptor::new("quit", "leave the interface").with_aliases(&["q", "exit"]),
        ]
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
        let items = command_candidates("", &commands(), &[]);
        assert_eq!(
            values(&items),
            vec!["/context", "/help", "/quit", "/reload", "/skills", "/tools"],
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

    /// A skill state, for the menu assertions.
    fn skill(name: &str, description: &str) -> harness_api::SkillState {
        harness_api::SkillState {
            name: harness_api::SkillName::new(name).expect("name"),
            description: description.to_string(),
            source: harness_api::SkillSource::Project,
            user_invocable: true,
            disable_model_invocation: false,
            allowed_tools: Vec::new(),
            argument_hint: None,
            license: None,
            compatibility: None,
            root: None,
            instructions_bytes: 10,
            resources: harness_api::SkillResources::default(),
            diagnostics: Vec::new(),
            active: false,
            arguments: None,
            active_chars: 0,
        }
    }

    #[test]
    fn installed_skills_are_offered_by_name_not_by_syntax() {
        let skills = vec![
            skill("pdf-tools", "Extract text from PDFs"),
            skill("playwright-cli", "Automate a browser"),
        ];
        // `/s` opens the command list, and the skills come with it by name.
        let candidates = command_candidates("s", &commands(), &skills);
        let offered = values(&candidates);
        assert!(offered.contains(&"/skills"), "{offered:?}");
        assert!(offered.contains(&"/skill:pdf-tools"), "{offered:?}");
        assert!(offered.contains(&"/skill:playwright-cli"), "{offered:?}");
        assert!(
            !offered.iter().any(|value| value.contains('<')),
            "no placeholder is ever offered: {offered:?}"
        );
        // `skill:` narrows to the skills themselves.
        assert_eq!(
            values(&command_candidates("skill:pdf", &commands(), &skills)),
            vec!["/skill:pdf-tools"]
        );
        // A skill that may not be invoked by the user is not offered.
        let mut hidden = skill("secret", "Internal only");
        hidden.user_invocable = false;
        assert!(
            !values(&command_candidates("secret", &commands(), &[hidden]))
                .contains(&"/skill:secret")
        );
    }

    #[test]
    fn argument_words_come_from_the_descriptor_hint() {
        let hint = Some("[search|info|update|remove] <name>");
        let words = values(&argument_candidates("", hint))
            .iter()
            .map(|word| (*word).to_string())
            .collect::<Vec<_>>();
        assert_eq!(words, vec!["search", "info", "update", "remove"]);
        assert_eq!(values(&argument_candidates("u", hint)), vec!["update"]);
        assert!(argument_candidates("zzz", hint).is_empty());
        assert!(argument_candidates("x", None).is_empty());
    }

    #[test]
    fn command_prefixes_filter_and_prefer_a_prefix_match() {
        assert_eq!(
            values(&command_candidates("re", &commands(), &[])),
            vec!["/reload"],
            "prefix match"
        );
        assert_eq!(
            values(&command_candidates("o", &commands(), &[])),
            vec!["/context", "/reload", "/tools"],
            "substring matches still show, in name order"
        );
        assert!(command_candidates("zzz", &commands(), &[]).is_empty());
    }

    #[test]
    fn a_long_skill_list_never_hides_the_commands() {
        let skills = (0..40)
            .map(|index| skill(&format!("skill-{index:02}"), "a skill"))
            .collect::<Vec<_>>();
        let candidates = command_candidates("", &commands(), &skills);
        assert_eq!(candidates.len(), LIMIT);
        let offered = values(&candidates);
        for command in ["/reload", "/tools", "/skills", "/context", "/help", "/quit"] {
            assert!(
                offered.contains(&command),
                "{command} must survive the skill list: {offered:?}"
            );
        }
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
