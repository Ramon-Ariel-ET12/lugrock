//! Where the harness looks for skill packages.
//!
//! The runtime does no discovery of its own: the composition layer names the
//! directories, and the harness indexes them. The layout follows the ecosystem
//! so packages installed by skills.sh, Claude Code, Codex or the Playwright CLI
//! are found without moving them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use harness_api::{SkillRoot, SkillSource};

/// Shared agent directory, used by Codex, Cursor, `OpenCode` and others.
pub const AGENTS_SKILLS: &str = ".agents/skills";

/// Claude Code's directory.
pub const CLAUDE_SKILLS: &str = ".claude/skills";

/// Directories owned by the user rather than by a project.
pub const USER_SKILLS: [&str; 3] = [".agents/skills", ".config/agents/skills", ".claude/skills"];

/// System-wide locations, checked first and then overridden by the user.
pub const SYSTEM_SKILLS: [&str; 2] = ["/usr/share/own-harness/skills", "/etc/own-harness/skills"];

/// Builds the root list.
///
/// Order is precedence: `extra` directories, then the project tree from the
/// working directory outwards, then the user's directories, then the system.
/// Sources carry the level, and the runtime resolves a name clash by source rank
/// first and by this order second.
#[must_use]
pub fn roots(working_dir: &Path, config_dir: &Path, extra: &[PathBuf]) -> Vec<SkillRoot> {
    let mut roots = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |path: PathBuf, source: SkillSource| {
        let key = path.to_string_lossy().to_string();
        if seen.insert(key) {
            roots.push(SkillRoot::new(path, source));
        }
    };

    for path in extra {
        push(path.clone(), SkillSource::Project);
    }
    // The nearest project directory wins, so the ancestors are added last-to-first.
    // The home directory is not a project: its skills belong to the user level.
    let home = home_dir();
    for ancestor in ancestors(working_dir) {
        let source = if home.as_deref() == Some(ancestor.as_path()) {
            SkillSource::User
        } else {
            SkillSource::Project
        };
        push(ancestor.join(AGENTS_SKILLS), source.clone());
        push(ancestor.join(CLAUDE_SKILLS), source);
    }
    push(config_dir.join("skills"), SkillSource::User);
    if let Some(home) = home {
        for relative in USER_SKILLS {
            push(home.join(relative), SkillSource::User);
        }
    }
    for path in SYSTEM_SKILLS {
        push(PathBuf::from(path), SkillSource::System);
    }
    roots
}

/// The working directory and its ancestors, outermost first.
#[must_use]
pub fn ancestors(working_dir: &Path) -> Vec<PathBuf> {
    let mut chain: Vec<PathBuf> = working_dir.ancestors().map(Path::to_path_buf).collect();
    chain.reverse();
    chain
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// One root, for `--list-skills`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootInfo {
    /// Directory that was searched.
    pub path: PathBuf,
    /// Level attributed to the packages found there.
    pub source: String,
    /// Whether the directory exists.
    pub exists: bool,
}

/// Describes the roots, so `--list-skills` can explain what was searched.
#[must_use]
pub fn describe(roots: &[SkillRoot]) -> Vec<RootInfo> {
    roots
        .iter()
        .filter(|root| root.required || root.path.exists())
        .map(|root| RootInfo {
            path: root.path.clone(),
            source: root.source.label(),
            exists: root.path.is_dir(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_project_tree_comes_before_the_user_and_system_levels() {
        let roots = roots(
            Path::new("/work/repo/sub"),
            Path::new("/home/u/.config/own-harness"),
            &[],
        );
        let labels: Vec<String> = roots
            .iter()
            .map(|root| format!("{} {}", root.source.label(), root.path.display()))
            .collect();
        assert!(
            labels
                .iter()
                .any(|label| label.contains("/work/.agents/skills")),
            "ancestors are searched: {labels:?}"
        );
        let project = roots
            .iter()
            .position(|root| root.path == Path::new("/work/repo/sub/.agents/skills"))
            .expect("nearest project dir");
        let user = roots
            .iter()
            .position(|root| root.path == Path::new("/home/u/.config/own-harness/skills"))
            .expect("config dir");
        assert!(project < user, "project roots come first");
        let system = roots
            .iter()
            .position(|root| root.source == SkillSource::System)
            .expect("system roots");
        assert!(user < system, "system roots come last");
    }

    #[test]
    fn explicit_directories_win_and_duplicates_are_dropped() {
        let extra = PathBuf::from("/work/repo/.agents/skills");
        let roots = roots(
            Path::new("/work/repo"),
            Path::new("/c"),
            &[extra.clone(), extra.clone()],
        );
        assert_eq!(roots[0].path, extra);
        assert_eq!(
            roots.iter().filter(|root| root.path == extra).count(),
            1,
            "a directory is searched once"
        );
    }
}
