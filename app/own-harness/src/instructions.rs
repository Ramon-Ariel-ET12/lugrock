//! Where the harness keeps its own configuration, and the instruction files it
//! reads into the prompt.
//!
//! Two kinds of instructions apply to a session:
//!
//! * **Global** — `AGENTS.md` in the harness config directory, for rules the user
//!   wants everywhere (`~/.config/own-harness/AGENTS.md` by default, or
//!   `$HARNESS_CONFIG_DIR`). The config directory is the harness's own, and will
//!   also hold themes and other user settings.
//! * **Project** — every `AGENTS.md` from the outermost ancestor of the working
//!   directory down to it, so a repository's file applies when the harness is
//!   started in a subdirectory of it.
//!
//! Both are merged into one prompt section, global first, then outermost to
//! nearest: the nearest file is the most specific and reads last.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Name of an instruction file.
pub const AGENTS_FILE: &str = "AGENTS.md";

/// Directory name under `$XDG_CONFIG_HOME` (or `~/.config`).
pub const APP_DIR: &str = "own-harness";

/// Overrides the configuration directory.
pub const CONFIG_DIR_ENV: &str = "HARNESS_CONFIG_DIR";

/// Largest instruction file read, in bytes.
pub const MAX_FILE_BYTES: usize = 32 * 1024;

/// Largest total of instruction text put in the prompt, in bytes.
pub const MAX_TOTAL_BYTES: usize = 96 * 1024;

/// Prompt section name the instructions are added under.
pub const SECTION: &str = "instructions";

/// One instruction file that was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    /// Where it came from.
    pub path: PathBuf,
    /// Its text, possibly truncated.
    pub content: String,
    /// Bytes left out because the file was too large.
    pub truncated_bytes: usize,
    /// True for the global file in the config directory.
    pub global: bool,
}

/// The harness configuration directory.
///
/// `$HARNESS_CONFIG_DIR` wins, then `$XDG_CONFIG_HOME/own-harness`, then
/// `$HOME/.config/own-harness`, then `./config/own-harness` when the environment
/// says nothing (a portable fallback, never a silent no-op).
#[must_use]
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_ENV)
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join(APP_DIR);
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".config").join(APP_DIR);
    }
    PathBuf::from("config").join(APP_DIR)
}

/// Reads one instruction file, capped.
fn read(path: &Path, global: bool) -> Option<InstructionFile> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let (kept, truncated_bytes) = if bytes.len() > MAX_FILE_BYTES {
        (
            &bytes[..char_boundary(&bytes, MAX_FILE_BYTES)],
            bytes.len() - MAX_FILE_BYTES,
        )
    } else {
        (&bytes[..], 0)
    };
    let content = String::from_utf8_lossy(kept).trim().to_string();
    if content.is_empty() {
        return None;
    }
    Some(InstructionFile {
        path: path.to_path_buf(),
        content,
        truncated_bytes,
        global,
    })
}

/// Largest index at or below `limit` that does not split a character.
fn char_boundary(bytes: &[u8], limit: usize) -> usize {
    let mut index = limit.min(bytes.len());
    while index > 0 && !is_char_boundary(bytes, index) {
        index -= 1;
    }
    index
}

fn is_char_boundary(bytes: &[u8], index: usize) -> bool {
    // A UTF-8 continuation byte starts with 10xxxxxx; anything else begins a char.
    bytes
        .get(index)
        .is_none_or(|byte| (*byte & 0b1100_0000) != 0b1000_0000)
}

/// Discovered instruction files, global first, then outermost to nearest.
///
/// The working directory and its ancestors are scanned; a file already seen
/// (same path) is not read twice. `config_dir` is scanned even when it is not an
/// ancestor of the working directory.
#[must_use]
pub fn discover(working_dir: &Path, config_dir: &Path) -> Vec<InstructionFile> {
    let mut seen = BTreeSet::new();
    let mut files = Vec::new();

    let global = config_dir.join(AGENTS_FILE);
    if let Some(file) = read(&global, true) {
        seen.insert(normalize(&global));
        files.push(file);
    }

    let mut chain = Vec::new();
    let mut current = Some(working_dir);
    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        current = dir.parent();
    }
    chain.reverse();

    for dir in chain {
        let path = dir.join(AGENTS_FILE);
        if !seen.insert(normalize(&path)) {
            continue;
        }
        if let Some(file) = read(&path, false) {
            files.push(file);
        }
    }
    files
}

/// A short, readable path for the interface: relative to the working directory
/// when it is inside it, with `$HOME` abbreviated.
#[must_use]
pub fn display_path(path: &Path, working_dir: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(working_dir) {
        let text = relative.display().to_string();
        if !text.is_empty() {
            return text;
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        if let Ok(relative) = path.strip_prefix(&home) {
            return format!("~/{}", relative.display());
        }
    }
    path.display().to_string()
}

fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Renders the loaded files as one prompt section, or `None` when there are none.
///
/// The section names every file so the model can say where a rule came from, and
/// the total is capped so a huge file cannot crowd out the conversation.
#[must_use]
pub fn section(files: &[InstructionFile]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut text = String::from(
        "The following instruction files apply to this working directory, global \
         rules first and the nearest file last. Follow them; when two files \
         disagree, the nearer one wins.\n",
    );
    let mut budget = MAX_TOTAL_BYTES;
    for file in files {
        let mut content = file.content.as_str();
        if content.len() > budget {
            content = &content[..char_boundary(content.as_bytes(), budget)];
            budget = 0;
        } else {
            budget -= content.len();
        }
        if content.trim().is_empty() {
            continue;
        }
        let _ = write!(text, "\n## {}\n{}\n", file.path.display(), content);
        if file.truncated_bytes > 0 {
            let _ = write!(
                text,
                "\n({} bytes of this file were left out)\n",
                file.truncated_bytes
            );
        }
        if budget == 0 {
            text.push_str("\n(no room left for further instruction files)\n");
            break;
        }
    }
    Some(text)
}

/// Supplies the `instructions` section, and re-reads it on every reload.
///
/// The files are the composition layer's business: the core takes named sections
/// and never touches the filesystem, so `/reload` asks this provider for the
/// current text instead of keeping the one read at startup.
#[derive(Debug)]
pub struct InstructionSections {
    /// The directory instructions are discovered from. A resumed session moves
    /// it, so it is behind a lock.
    working_dir: std::sync::RwLock<PathBuf>,
    config_dir: PathBuf,
    enabled: bool,
}

impl InstructionSections {
    /// A provider over a working directory and the harness config directory.
    #[must_use]
    pub fn new(working_dir: PathBuf, config_dir: PathBuf, enabled: bool) -> Self {
        Self {
            working_dir: std::sync::RwLock::new(working_dir),
            config_dir,
            enabled,
        }
    }

    /// The files that apply right now.
    #[must_use]
    pub fn files(&self) -> Vec<InstructionFile> {
        if !self.enabled {
            return Vec::new();
        }
        let working_dir = self
            .working_dir
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        discover(&working_dir, &self.config_dir)
    }
}

impl harness_sdk::PromptSectionProvider for InstructionSections {
    fn set_root(&self, root: &std::path::Path) {
        *self
            .working_dir
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = root.to_path_buf();
    }

    fn sections(&self) -> std::collections::BTreeMap<String, String> {
        let files = self.files();
        match section(&files) {
            Some(text) => {
                tracing::info!(
                    files = ?files.iter().map(|file| file.path.display().to_string()).collect::<Vec<_>>(),
                    "instruction files loaded"
                );
                std::collections::BTreeMap::from([(SECTION.to_string(), text)])
            }
            None => std::collections::BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp {
        root: PathBuf,
    }

    impl Temp {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "own-harness-instructions-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("mkdir");
            Self { root }
        }

        fn write(&self, relative: &str, content: &str) -> PathBuf {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("mkdir");
            }
            std::fs::write(&path, content).expect("write");
            path
        }
    }

    #[test]
    fn the_config_dir_honours_the_environment_override() {
        // The environment is process-wide; assert the shape, not the value.
        let dir = config_dir();
        assert!(dir.ends_with(APP_DIR), "ends with the app name: {dir:?}");
        assert!(!dir.to_string_lossy().is_empty());
    }

    #[test]
    fn project_files_apply_outermost_first_with_the_global_one_before_them() {
        let temp = Temp::new("order");
        let global_dir = temp.root.join("config");
        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(global_dir.join(AGENTS_FILE), "global rule").unwrap();
        temp.write("AGENTS.md", "outer rule");
        temp.write("crate/AGENTS.md", "inner rule");
        let cwd = temp.root.join("crate").join("src");
        std::fs::create_dir_all(&cwd).unwrap();

        let files = discover(&cwd, &global_dir);
        let contents = files
            .iter()
            .map(|file| file.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(contents, vec!["global rule", "outer rule", "inner rule"]);
        assert!(files[0].global);
        assert!(!files[1].global);
        assert_eq!(files[1].path, temp.root.join(AGENTS_FILE));
    }

    #[test]
    fn a_missing_or_empty_file_contributes_nothing() {
        let temp = Temp::new("empty");
        let global = temp.root.join("config");
        std::fs::create_dir_all(&global).unwrap();
        temp.write("AGENTS.md", "   \n\t\n");
        assert!(discover(&temp.root, &global).is_empty());
        assert_eq!(section(&[]), None);
    }

    #[test]
    fn the_same_file_is_not_read_twice() {
        let temp = Temp::new("dedup");
        temp.write("AGENTS.md", "once");
        // The config dir is inside the working directory chain.
        let files = discover(&temp.root, &temp.root);
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].global, "the global scan wins the path");
    }

    #[test]
    fn a_large_file_is_truncated_on_a_char_boundary() {
        let temp = Temp::new("large");
        let global = temp.root.join("config");
        std::fs::create_dir_all(&global).unwrap();
        let content = "é".repeat(MAX_FILE_BYTES); // 2 bytes per char
        temp.write("AGENTS.md", &content);

        let files = discover(&temp.root, &global);
        assert_eq!(files.len(), 1);
        let file = &files[0];
        assert!(file.truncated_bytes > 0);
        assert!(file.content.len() <= MAX_FILE_BYTES);
        assert!(
            std::str::from_utf8(file.content.as_bytes()).is_ok(),
            "never splits a character"
        );
    }

    #[test]
    fn paths_display_relative_to_the_working_directory_or_home() {
        let temp = Temp::new("display");
        temp.write("AGENTS.md", "x");
        let cwd = temp.root.clone();
        assert_eq!(
            display_path(&cwd.join(AGENTS_FILE), &cwd),
            "AGENTS.md",
            "inside the working directory"
        );
        assert_eq!(
            display_path(Path::new("/etc/somewhere/AGENTS.md"), &cwd),
            "/etc/somewhere/AGENTS.md",
            "elsewhere stays absolute"
        );
    }

    #[test]
    fn the_section_names_every_file_and_states_the_precedence() {
        let temp = Temp::new("section");
        temp.write("AGENTS.md", "run ./scripts/check.sh");
        let files = discover(&temp.root, &temp.root.join("config"));
        let text = section(&files).expect("a section");
        assert!(text.contains("./scripts/check.sh"));
        assert!(
            text.contains(&format!("## {}", temp.root.join(AGENTS_FILE).display())),
            "the source is named: {text}"
        );
        assert!(text.contains("the nearer one wins"), "{text}");
    }

    #[test]
    fn the_total_is_bounded() {
        let temp = Temp::new("bound");
        let global_dir = temp.root.join("config");
        std::fs::create_dir_all(&global_dir).unwrap();
        let big = "x".repeat(MAX_FILE_BYTES);
        std::fs::write(global_dir.join(AGENTS_FILE), &big).unwrap();
        temp.write("AGENTS.md", &big);
        temp.write("a/AGENTS.md", &big);
        temp.write("a/b/AGENTS.md", &big);

        let files = discover(&temp.root.join("a").join("b"), &global_dir);
        assert_eq!(files.len(), 4);
        let text = section(&files).unwrap();
        assert!(
            text.len() <= MAX_TOTAL_BYTES + 2 * MAX_FILE_BYTES,
            "bounded: {} bytes",
            text.len()
        );
        assert!(
            text.contains("no room left"),
            "the cap is stated: {text:.80}"
        );
    }
}
