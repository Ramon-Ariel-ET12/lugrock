//! Security modes: what the harness may do, expressed as data.
//!
//! A mode is a Markdown file with YAML-subset frontmatter (the same reader the
//! skills subsystem uses). `plan` and `auto` are compiled in so the harness works
//! with no configuration at all; a file with the same name overrides a built-in,
//! and any other file adds a mode, so a user introduces `careful`, `review` or
//! `unrestricted` without touching Rust.
//!
//! The frontmatter maps named *effects* to `allow`, `ask` or `deny`:
//!
//! ```text
//! ---
//! name: careful
//! title: Careful
//! description: Ask before anything that writes.
//! effects:
//!   read: allow
//!   write_workspace: ask
//!   network: deny
//! unknown_tool: deny
//! ---
//! ```
//!
//! An effect a file does not mention is **denied**: a mode is a whitelist, and a
//! typo must not silently open something.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness_sdk::frontmatter;
use serde_json::Value;

use crate::rules::Decision;

/// A compiled-in mode.
pub struct Builtin {
    /// Mode name.
    pub name: &'static str,
    /// Mode source text.
    pub text: &'static str,
}

/// The modes every harness has.
pub const BUILTINS: &[Builtin] = &[
    Builtin {
        name: "plan",
        text: include_str!("../modes/plan.md"),
    },
    Builtin {
        name: "auto",
        text: include_str!("../modes/auto.md"),
    },
];

/// What a mode permits, effect by effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effects {
    /// Reading an ordinary file.
    pub read: Decision,
    /// Writing inside the workspace.
    pub write_workspace: Decision,
    /// Writing inside the session's temporary directory.
    pub write_scratch: Decision,
    /// Writing outside the workspace and the temporary directory.
    pub write_outside: Decision,
    /// Deleting inside the workspace.
    pub delete_workspace: Decision,
    /// Deleting outside the workspace and the temporary directory.
    pub delete_outside: Decision,
    /// Reaching the network.
    pub network: Decision,
    /// Running code: builds, tests, interpreters, scripts.
    pub code: Decision,
    /// A request the analyzer could not resolve.
    pub unknown: Decision,
    /// A command the parser rejected.
    pub unparseable: Decision,
    /// A command that prints the process environment (`printenv`, `env`).
    ///
    /// The child's environment is constructed, so this is not a leak on its own;
    /// it is closed by default because a printed-and-encoded environment leaves
    /// nothing for the output filter to recognise.
    pub environment: Decision,
}

impl Default for Effects {
    /// Deny everything. A mode is a whitelist; a missing knob is closed.
    fn default() -> Self {
        Self {
            read: Decision::Deny,
            write_workspace: Decision::Deny,
            write_scratch: Decision::Deny,
            write_outside: Decision::Deny,
            delete_workspace: Decision::Deny,
            delete_outside: Decision::Deny,
            network: Decision::Deny,
            code: Decision::Deny,
            unknown: Decision::Deny,
            unparseable: Decision::Deny,
            environment: Decision::Deny,
        }
    }
}

impl Effects {
    /// Every knob with its name, for listings and diagnostics.
    #[must_use]
    pub fn entries(&self) -> [(&'static str, Decision); 11] {
        [
            ("read", self.read),
            ("write_workspace", self.write_workspace),
            ("write_scratch", self.write_scratch),
            ("write_outside", self.write_outside),
            ("delete_workspace", self.delete_workspace),
            ("delete_outside", self.delete_outside),
            ("network", self.network),
            ("code", self.code),
            ("unknown", self.unknown),
            ("unparseable", self.unparseable),
            ("environment", self.environment),
        ]
    }
}

/// One security mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mode {
    /// Name used to select it (`auto`).
    pub name: String,
    /// Display title.
    pub title: String,
    /// One-line description.
    pub description: String,
    /// Sort order in listings.
    pub order: i64,
    /// Effect decisions.
    pub effects: Effects,
    /// Default decision for a tool no analyzer understands.
    pub unknown_tool: Decision,
    /// Per-tool overrides of [`Self::unknown_tool`].
    pub tools: BTreeMap<String, Decision>,
    /// Where the mode came from (`built-in`, a file path).
    pub source: String,
    /// The documentation body, shown by `/guardrails mode <name>`.
    pub body: String,
}

/// Why a mode file could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModeError {
    /// The file is not valid frontmatter.
    #[error("{path}: {reason}")]
    Frontmatter {
        /// The file.
        path: String,
        /// The parser's message.
        reason: String,
    },
    /// A field is missing or malformed.
    #[error("{path}: {reason}")]
    Field {
        /// The file.
        path: String,
        /// What is wrong.
        reason: String,
    },
    /// The file system could not be read.
    #[error("{path}: {reason}")]
    Io {
        /// The directory or file.
        path: String,
        /// The underlying message.
        reason: String,
    },
}

fn as_string(fields: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    match fields.get(key)? {
        Value::String(text) => Some(text.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn as_decision(fields: &BTreeMap<String, Value>, key: &str) -> Result<Option<Decision>, String> {
    let Some(value) = fields.get(key) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| format!("`{key}` must be allow, ask or deny"))?;
    Decision::parse(text)
        .map(Some)
        .ok_or_else(|| format!("`{key}: {text}` is not allow, ask or deny"))
}

impl Mode {
    /// The decision this mode applies to a tool no analyzer understands.
    #[must_use]
    pub fn decision_for_tool(&self, tool: &str) -> Decision {
        self.tools.get(tool).copied().unwrap_or(self.unknown_tool)
    }

    /// Parses a mode from Markdown text.
    ///
    /// `fallback_name` is the file stem, used when the frontmatter omits `name`.
    pub fn parse(text: &str, fallback_name: &str, source: &str) -> Result<Self, ModeError> {
        let front = frontmatter::parse(text).map_err(|error| ModeError::Frontmatter {
            path: source.to_string(),
            reason: error.to_string(),
        })?;
        let fields = &front.fields;

        let name = as_string(fields, "name").unwrap_or_else(|| fallback_name.to_string());
        if name.trim().is_empty() {
            return Err(ModeError::Field {
                path: source.to_string(),
                reason: "`name` must not be empty".into(),
            });
        }
        let mut effects = Effects::default();
        if let Some(value) = fields.get("effects") {
            let map = value.as_object().ok_or_else(|| ModeError::Field {
                path: source.to_string(),
                reason: "`effects` must be a map of effect names to allow/ask/deny".into(),
            })?;
            for (key, value) in map {
                let text = value.as_str().ok_or_else(|| ModeError::Field {
                    path: source.to_string(),
                    reason: format!("`effects.{key}` must be a string"),
                })?;
                let decision = Decision::parse(text).ok_or_else(|| ModeError::Field {
                    path: source.to_string(),
                    reason: format!("`effects.{key}: {text}` is not allow, ask or deny"),
                })?;
                match key.as_str() {
                    "read" => effects.read = decision,
                    "write_workspace" => effects.write_workspace = decision,
                    "write_scratch" => effects.write_scratch = decision,
                    "write_outside" => effects.write_outside = decision,
                    "delete_workspace" => effects.delete_workspace = decision,
                    "delete_outside" => effects.delete_outside = decision,
                    "network" => effects.network = decision,
                    "code" => effects.code = decision,
                    "unknown" => effects.unknown = decision,
                    "unparseable" => effects.unparseable = decision,
                    "environment" => effects.environment = decision,
                    other => {
                        return Err(ModeError::Field {
                            path: source.to_string(),
                            reason: format!(
                                "unknown effect `{other}` (known: read, write_workspace, \
                                 write_scratch, write_outside, delete_workspace, delete_outside, \
                                 network, code, unknown, unparseable, environment)"
                            ),
                        });
                    }
                }
            }
        }
        let unknown_tool = as_decision(fields, "unknown_tool")
            .map_err(|reason| ModeError::Field {
                path: source.to_string(),
                reason,
            })?
            .unwrap_or(Decision::Deny);
        let mut tools = BTreeMap::new();
        if let Some(value) = fields.get("tools") {
            let map = value.as_object().ok_or_else(|| ModeError::Field {
                path: source.to_string(),
                reason: "`tools` must be a map of tool names to allow/ask/deny".into(),
            })?;
            for (tool, value) in map {
                let Some(decision) = value.as_str().and_then(Decision::parse) else {
                    return Err(ModeError::Field {
                        path: source.to_string(),
                        reason: format!("`tools.{tool}` must be allow, ask or deny"),
                    });
                };
                tools.insert(tool.clone(), decision);
            }
        }
        let order = as_string(fields, "order")
            .and_then(|text| text.parse::<i64>().ok())
            .unwrap_or(100);

        Ok(Self {
            title: as_string(fields, "title").unwrap_or_else(|| name.clone()),
            description: as_string(fields, "description").unwrap_or_default(),
            name,
            order,
            effects,
            unknown_tool,
            tools,
            source: source.to_string(),
            body: front.body.trim().to_string(),
        })
    }
}

/// The modes a harness can select, by name.
#[derive(Debug, Clone, Default)]
pub struct ModeSet {
    /// Modes by name.
    pub modes: BTreeMap<String, Mode>,
    /// Problems found while loading user modes.
    pub diagnostics: Vec<String>,
}

impl ModeSet {
    /// Loads the built-in modes.
    #[must_use]
    pub fn builtins() -> Self {
        let mut set = Self::default();
        for builtin in BUILTINS {
            match Mode::parse(builtin.text, builtin.name, "built-in") {
                Ok(mode) => {
                    set.modes.insert(mode.name.clone(), mode);
                }
                Err(error) => {
                    // A built-in that does not parse is a programming error; the
                    // diagnostic still gets out instead of a silent disappearance.
                    set.diagnostics
                        .push(format!("built-in mode `{}`: {error}", builtin.name));
                }
            }
        }
        set
    }

    /// Loads every `*.md` mode in `dir`, overriding an existing mode of the same
    /// name. A missing directory is not an error; a broken file is a diagnostic.
    ///
    /// A built-in mode is an immutable floor: a file that tries to redefine
    /// `plan` or `auto` is reported and skipped, from either source. A custom
    /// mode is a new name; it never replaces one of these. The workspace file
    /// arrives with the checkout, so it also cannot replace a mode the user
    /// defined.
    pub fn load_dir(&mut self, dir: &Path, source: crate::config::Source) {
        let label = source.label();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.diagnostics.push(format!("{}: {error}", dir.display()));
                return;
            }
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        for path in paths {
            let origin = format!("{label}:{}", path.display());
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    self.diagnostics
                        .push(format!("{}: {error}", path.display()));
                    continue;
                }
            };
            let fallback = path.file_stem().map_or_else(
                || "mode".to_string(),
                |stem| stem.to_string_lossy().to_string(),
            );
            match Mode::parse(&text, &fallback, &origin) {
                Ok(mode) => {
                    if let Some(previous) = self.modes.get(&mode.name) {
                        if previous.source == "built-in" {
                            // A built-in mode is a floor, not a default.
                            self.diagnostics.push(format!(
                                "{}: `{}` is a built-in mode and cannot be redefined; \
                                 the built-in one is used",
                                path.display(),
                                mode.name
                            ));
                            continue;
                        }
                        if !source.may_weaken() {
                            self.diagnostics.push(format!(
                                "{}: overrides the mode from {}; a workspace file cannot \
                                 replace a mode, so the other one is used",
                                path.display(),
                                previous.source
                            ));
                            continue;
                        }
                        if !previous.source.starts_with("user:") {
                            self.diagnostics.push(format!(
                                "{}: overrides the mode from {}; add a mode with a new name \
                                 instead, so the other one is kept",
                                path.display(),
                                previous.source
                            ));
                            continue;
                        }
                        self.diagnostics.push(format!(
                            "{}: overrides the mode from {}",
                            path.display(),
                            previous.source
                        ));
                    }
                    self.modes.insert(mode.name.clone(), mode);
                }
                Err(error) => self.diagnostics.push(error.to_string()),
            }
        }
    }

    /// The mode with this name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Mode> {
        self.modes.get(name)
    }

    /// Modes in display order.
    #[must_use]
    pub fn list(&self) -> Vec<&Mode> {
        let mut modes: Vec<&Mode> = self.modes.values().collect();
        modes.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.name.cmp(&b.name)));
        modes
    }

    /// Comma-separated names, for an unknown-mode error.
    #[must_use]
    pub fn names(&self) -> String {
        self.list()
            .iter()
            .map(|mode| mode.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_modes_parse_and_say_what_they_mean() {
        let set = ModeSet::builtins();
        assert!(set.diagnostics.is_empty(), "{:?}", set.diagnostics);
        let plan = set.get("plan").expect("plan");
        assert_eq!(plan.effects.read, Decision::Allow);
        assert_eq!(plan.effects.write_workspace, Decision::Deny);
        assert_eq!(plan.effects.write_scratch, Decision::Allow);
        assert_eq!(plan.effects.code, Decision::Deny);
        assert_eq!(plan.effects.network, Decision::Deny);
        assert_eq!(plan.unknown_tool, Decision::Deny);
        assert_eq!(plan.decision_for_tool("skill"), Decision::Allow);
        assert_eq!(plan.decision_for_tool("bash"), Decision::Deny);
        assert!(!plan.body.is_empty());

        let auto = set.get("auto").expect("auto");
        assert_eq!(auto.effects.write_workspace, Decision::Allow);
        assert_eq!(auto.effects.delete_workspace, Decision::Allow);
        assert_eq!(auto.effects.network, Decision::Ask);
        assert_eq!(auto.effects.unknown, Decision::Ask);
        assert_eq!(auto.effects.write_outside, Decision::Ask);
    }

    #[test]
    fn an_unmentioned_effect_is_denied() {
        let mode = Mode::parse(
            "---\nname: careful\neffects:\n  read: allow\n---\n",
            "x",
            "test",
        )
        .expect("parse");
        assert_eq!(mode.effects.read, Decision::Allow);
        assert_eq!(mode.effects.write_workspace, Decision::Deny);
        assert_eq!(mode.effects.network, Decision::Deny);
        assert_eq!(mode.unknown_tool, Decision::Deny);
    }

    #[test]
    fn an_unknown_effect_or_decision_is_an_error() {
        let error = Mode::parse(
            "---\nname: x\neffects:\n  write_everything: allow\n---\n",
            "x",
            "test",
        )
        .expect_err("unknown effect");
        assert!(error.to_string().contains("unknown effect"), "{error}");

        let error = Mode::parse("---\nname: x\neffects:\n  read: maybe\n---\n", "x", "test")
            .expect_err("unknown decision");
        assert!(error.to_string().contains("maybe"), "{error}");
    }

    #[test]
    fn a_missing_name_falls_back_to_the_file_stem() {
        let mode =
            Mode::parse("---\neffects:\n  read: allow\n---\n", "careful", "test").expect("parse");
        assert_eq!(mode.name, "careful");
        assert_eq!(mode.title, "careful");
    }

    #[test]
    fn builtin_modes_are_a_floor_and_broken_files_are_diagnostics() {
        let dir = std::env::temp_dir().join(format!("guardrails-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join("auto.md"), "---\nname: auto\ntitle: Mine\n---\n").expect("write");
        std::fs::write(
            dir.join("review.md"),
            "---\nname: review\neffects:\n  read: allow\n---\n",
        )
        .expect("write");
        std::fs::write(dir.join("broken.md"), "not frontmatter").expect("write");
        std::fs::write(dir.join("ignore.txt"), "---\nname: nope\n---\n").expect("write");

        let mut set = ModeSet::builtins();
        set.load_dir(&dir, crate::config::Source::User);
        assert_ne!(
            set.get("auto").expect("auto").title,
            "Mine",
            "a built-in mode cannot be redefined by a file"
        );
        assert!(set.get("review").is_some());
        assert!(set.get("nope").is_none(), "only .md files are modes");
        assert_eq!(set.diagnostics.len(), 2, "{:?}", set.diagnostics);
        assert!(
            set.diagnostics
                .iter()
                .any(|line| line.contains("cannot be redefined")),
            "{:?}",
            set.diagnostics
        );
        let names = set.names();
        assert!(names.contains("plan") && names.contains("auto") && names.contains("review"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
