//! Guardrails configuration: two Markdown files, merged.
//!
//! ```text
//! <config dir>/guardrails/config.md              user, lowest precedence
//! <workspace>/.agents/guardrails/config.md       workspace, higher precedence
//! ```
//!
//! Both use YAML-subset frontmatter (the same reader as `SKILL.md`), and both
//! may carry a Markdown body explaining the rules. The directories follow the
//! harness's existing layout — the config directory is
//! `$HARNESS_CONFIG_DIR`, then `$XDG_CONFIG_HOME/own-harness`, then
//! `~/.config/own-harness`, then `./config/own-harness`; the workspace directory
//! is `.agents/` inside the project, beside `.agents/skills`.
//!
//! ```text
//! ---
//! mode: auto
//! tools:
//!   bash: deny                     # a blanket deny for a tool
//! paths:
//!   ask:  ["/tmp/**"]
//!   deny: ["~/Documents/**"]
//! commands:
//!   allow: ["git status *", "cargo test *"]
//!   ask:   ["git push *"]
//!   deny:  ["git clean *"]
//! sandbox:
//!   mode: preferred                # preferred | required | off
//!   extra_write: ["/data/cache"]
//! sensitive:
//!   extra: ["**/prod-secrets/**"]
//!   allow: ["**/.env.example"]
//! redact: true
//! ---
//! ```
//!
//! Merge rules: the workspace file wins for scalar settings (`mode`, `redact`,
//! each `sandbox` key); rules from both files apply together, and the engine
//! takes the strictest decision, so a workspace rule can never weaken the user's
//! `deny` — only the other way round. A file that exists but cannot be read is
//! **fatal**: Guardrails then denies every tool call instead of running with a
//! configuration nobody can see.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness_api::frontmatter;
use serde_json::Value;

use crate::modes::{ModeError, ModeSet};
use crate::rules::{Decision, Rule, RuleSet, RuleSubject};

/// How strictly the OS-level sandbox is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    /// Apply the boundary when a launcher is available; the tool result says
    /// which. Never silently changes a decision.
    #[default]
    Preferred,
    /// Refuse to run a process-spawning tool when no boundary can be applied.
    Required,
    /// Do not apply a boundary. The static policy is then the only layer.
    Off,
}

impl SandboxMode {
    /// Parses `preferred`, `required` or `off`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "preferred" | "auto" => Some(Self::Preferred),
            "required" | "strict" | "on" => Some(Self::Required),
            "off" | "none" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }

    /// The name used in configuration.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preferred => "preferred",
            Self::Required => "required",
            Self::Off => "off",
        }
    }
}

/// Sandbox settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxSettings {
    /// How strictly a boundary is required.
    pub mode: SandboxMode,
    /// Launcher executable; `None` means "the sibling of the harness binary".
    pub launcher: Option<PathBuf>,
    /// Extra directories the sandboxed process may write.
    pub extra_write: Vec<PathBuf>,
    /// Per-config override of the network boundary; `None` follows the mode.
    pub network: Option<bool>,
}

/// The merged configuration of one harness.
#[derive(Debug, Clone)]
pub struct Config {
    /// Selected mode, when a file names one.
    pub mode: Option<String>,
    /// User rules from every file.
    pub rules: RuleSet,
    /// Sandbox settings (workspace file wins per key).
    pub sandbox: SandboxSettings,
    /// Extra path globs treated as sensitive.
    pub sensitive_extra: Vec<String>,
    /// Exact paths or globs exempted from the sensitive floor (a template).
    pub sensitive_allow: Vec<String>,
    /// Redact secrets from tool output.
    pub redact: bool,
    /// Files that contributed.
    pub sources: Vec<PathBuf>,
    /// Non-fatal problems, shown by `/guardrails`.
    pub diagnostics: Vec<String>,
    /// A fatal problem: when set, every tool call is denied.
    pub fatal: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: None,
            rules: RuleSet::default(),
            sandbox: SandboxSettings::default(),
            sensitive_extra: Vec::new(),
            sensitive_allow: Vec::new(),
            redact: true,
            sources: Vec::new(),
            diagnostics: Vec::new(),
            fatal: None,
        }
    }
}

/// Where Guardrails looks for its files.
#[derive(Debug, Clone)]
pub struct SearchPaths {
    /// The harness config directory (holds `guardrails/config.md`).
    pub config_dir: PathBuf,
    /// The workspace root (holds `.agents/guardrails/config.md`).
    pub working_dir: PathBuf,
}

impl SearchPaths {
    /// The user configuration directory.
    #[must_use]
    pub fn user_dir(&self) -> PathBuf {
        self.config_dir.join("guardrails")
    }

    /// The workspace configuration directory.
    #[must_use]
    pub fn workspace_dir(&self) -> PathBuf {
        self.working_dir.join(".agents").join("guardrails")
    }
}

impl Config {
    /// Loads and merges the user and workspace files.
    ///
    /// Missing files and directories are normal; a file that exists but cannot
    /// be parsed or read sets [`Self::fatal`].
    #[must_use]
    pub fn load(paths: &SearchPaths, modes: &mut ModeSet) -> Self {
        let mut config = Self::default();

        let user = paths.user_dir();
        let workspace = paths.workspace_dir();
        config.read_file(&user.join("config.md"), "user", &paths.working_dir);
        modes.load_dir(&user.join("modes"), "user");
        config.read_file(
            &workspace.join("config.md"),
            "workspace",
            &paths.working_dir,
        );
        modes.load_dir(&workspace.join("modes"), "workspace");
        config.diagnostics.extend(modes.diagnostics.iter().cloned());
        config
    }

    fn read_file(&mut self, path: &Path, label: &str, workspace: &Path) {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.fatal(format!("{}: {error}", path.display()));
                return;
            }
        };
        self.sources.push(path.to_path_buf());
        match frontmatter::parse(&text) {
            Ok(front) => self.apply(&front.fields, label, path, workspace),
            Err(error) => self.fatal(format!("{}: {error}", path.display())),
        }
    }

    fn fatal(&mut self, message: String) {
        if self.fatal.is_none() {
            self.fatal = Some(message);
        } else if let Some(existing) = &mut self.fatal {
            existing.push_str("; ");
            existing.push_str(&message);
        }
    }

    fn apply(
        &mut self,
        fields: &BTreeMap<String, Value>,
        label: &str,
        path: &Path,
        workspace: &Path,
    ) {
        if let Some(value) = fields.get("mode") {
            match value.as_str() {
                Some(mode) if !mode.trim().is_empty() => {
                    self.mode = Some(mode.trim().to_string());
                }
                _ => self.fatal(format!(
                    "{}: `mode` must be a non-empty string",
                    path.display()
                )),
            }
        }
        if let Some(value) = fields.get("redact") {
            match value.as_bool() {
                Some(redact) => self.redact = redact,
                None => self.fatal(format!(
                    "{}: `redact` must be true or false",
                    path.display()
                )),
            }
        }

        let source = format!("{label}:{}", path.display());
        self.apply_rules(fields, &source, workspace, path);
        self.apply_sandbox(fields, path, workspace);
        self.apply_sensitive(fields, path, workspace);
    }

    fn apply_rules(
        &mut self,
        fields: &BTreeMap<String, Value>,
        source: &str,
        workspace: &Path,
        path: &Path,
    ) {
        if let Some(value) = fields.get("tools") {
            match value.as_object() {
                Some(map) => {
                    for (tool, decision) in map {
                        let Some(decision) = decision.as_str().and_then(Decision::parse) else {
                            self.fatal(format!(
                                "{}: `tools.{tool}` must be allow, ask or deny",
                                path.display()
                            ));
                            continue;
                        };
                        self.rules.push(Rule {
                            subject: RuleSubject::Tool,
                            decision,
                            tool: Some(tool.clone()),
                            source: source.to_string(),
                        });
                    }
                }
                None => self.fatal(format!(
                    "{}: `tools` must be a map of tool names",
                    path.display()
                )),
            }
        }

        for (key, subject) in [("paths", "path"), ("commands", "command")] {
            let Some(value) = fields.get(key) else {
                continue;
            };
            let Some(map) = value.as_object() else {
                self.fatal(format!(
                    "{}: `{key}` must be a map of decision lists",
                    path.display()
                ));
                continue;
            };
            for (decision_name, patterns) in map {
                let Some(decision) = Decision::parse(decision_name) else {
                    self.fatal(format!(
                        "{}: `{key}.{decision_name}` is not allow, ask or deny",
                        path.display()
                    ));
                    continue;
                };
                let Some(patterns) = patterns.as_array() else {
                    self.fatal(format!(
                        "{}: `{key}.{decision_name}` must be a list",
                        path.display()
                    ));
                    continue;
                };
                for pattern in patterns {
                    let Some(pattern) = pattern.as_str() else {
                        self.fatal(format!(
                            "{}: `{key}.{decision_name}` must contain strings",
                            path.display()
                        ));
                        continue;
                    };
                    let subject = match subject {
                        "path" => RuleSubject::Path(resolve_pattern(pattern, workspace)),
                        _ => RuleSubject::Command(pattern.trim().to_string()),
                    };
                    self.rules.push(Rule {
                        subject,
                        decision,
                        tool: Some("bash".to_string()),
                        source: source.to_string(),
                    });
                }
            }
        }
    }

    fn apply_sandbox(&mut self, fields: &BTreeMap<String, Value>, path: &Path, workspace: &Path) {
        let Some(value) = fields.get("sandbox") else {
            return;
        };
        let Some(map) = value.as_object() else {
            self.fatal(format!("{}: `sandbox` must be a map", path.display()));
            return;
        };
        if let Some(mode) = map.get("mode") {
            match mode.as_str().and_then(SandboxMode::parse) {
                Some(mode) => self.sandbox.mode = mode,
                None => self.fatal(format!(
                    "{}: `sandbox.mode` must be preferred, required or off",
                    path.display()
                )),
            }
        }
        if let Some(launcher) = map.get("launcher") {
            match launcher.as_str() {
                Some(value) if !value.trim().is_empty() => {
                    self.sandbox.launcher = Some(resolve_dir(value.trim(), workspace));
                }
                _ => self.fatal(format!(
                    "{}: `sandbox.launcher` must be a path",
                    path.display()
                )),
            }
        }
        if let Some(writes) = map.get("extra_write") {
            match string_list(writes) {
                Some(values) => {
                    self.sandbox.extra_write = values
                        .into_iter()
                        .map(|value| resolve_dir(&value, workspace))
                        .collect();
                }
                None => self.fatal(format!(
                    "{}: `sandbox.extra_write` must be a list of paths",
                    path.display()
                )),
            }
        }
        if let Some(network) = map.get("network") {
            match network.as_str().map(str::trim) {
                Some("inherit") => self.sandbox.network = None,
                Some("deny" | "off" | "blocked") => self.sandbox.network = Some(false),
                Some("allow" | "on" | "open") => self.sandbox.network = Some(true),
                _ => self.fatal(format!(
                    "{}: `sandbox.network` must be inherit, deny or allow",
                    path.display()
                )),
            }
        }
    }

    fn apply_sensitive(&mut self, fields: &BTreeMap<String, Value>, path: &Path, workspace: &Path) {
        let Some(value) = fields.get("sensitive") else {
            return;
        };
        let Some(map) = value.as_object() else {
            self.fatal(format!("{}: `sensitive` must be a map", path.display()));
            return;
        };
        if let Some(extra) = map.get("extra") {
            match string_list(extra) {
                Some(values) => self.sensitive_extra.extend(
                    values
                        .into_iter()
                        .map(|value| resolve_pattern(&value, workspace)),
                ),
                None => self.fatal(format!(
                    "{}: `sensitive.extra` must be a list of globs",
                    path.display()
                )),
            }
        }
        if let Some(allowed) = map.get("allow") {
            match string_list(allowed) {
                Some(values) => self.sensitive_allow.extend(
                    values
                        .into_iter()
                        .map(|value| resolve_pattern(&value, workspace)),
                ),
                None => self.fatal(format!(
                    "{}: `sensitive.allow` must be a list of globs",
                    path.display()
                )),
            }
        }
    }
}

fn string_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_string))
        .collect()
}

/// Turns `~`, a relative path or an absolute one into a pattern usable against
/// absolute paths. The workspace is the base for a relative pattern.
#[must_use]
pub fn resolve_pattern(pattern: &str, workspace: &Path) -> String {
    let pattern = expand_home(pattern);
    if Path::new(&pattern).is_absolute() {
        normalize_text(&pattern)
    } else {
        normalize_text(&format!("{}/{}", workspace.display(), pattern))
    }
}

/// The same resolution for a directory setting.
#[must_use]
pub fn resolve_dir(value: &str, workspace: &Path) -> PathBuf {
    let value = expand_home(value);
    let path = Path::new(&value);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

fn expand_home(value: &str) -> String {
    let Some(home) = std::env::var_os("HOME") else {
        return value.to_string();
    };
    let home = PathBuf::from(home);
    if value == "~" {
        home.display().to_string()
    } else if let Some(rest) = value.strip_prefix("~/") {
        format!("{}/{}", home.display(), rest)
    } else {
        value.to_string()
    }
}

/// Lexically removes `.` and `..` so a pattern never contains them.
fn normalize_text(value: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

/// The mode a configuration selects, if any.
pub fn selected_mode(config: &Config, modes: &ModeSet) -> Result<String, ModeError> {
    let name = config.mode.clone().unwrap_or_else(|| "auto".to_string());
    if modes.get(&name).is_some() {
        Ok(name)
    } else {
        Err(ModeError::Field {
            path: "configuration".to_string(),
            reason: format!("unknown mode `{name}` (available: {})", modes.names()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> PathBuf {
        PathBuf::from("/work/project")
    }

    #[test]
    fn rules_merge_from_both_files_and_the_strictest_wins() {
        let mut modes = ModeSet::builtins();
        let dir = std::env::temp_dir().join(format!("guardrails-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = dir.join("user").join("guardrails");
        let project = dir.join("project").join(".agents").join("guardrails");
        std::fs::create_dir_all(&user).expect("user dir");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::write(
            user.join("config.md"),
            "---\nmode: plan\ncommands:\n  allow: [\"git status *\"]\n---\nuser rules\n",
        )
        .expect("write");
        std::fs::write(
            project.join("config.md"),
            "---\nmode: auto\ncommands:\n  deny: [\"git push *\"]\nsandbox:\n  mode: required\n---\n",
        )
        .expect("write");
        let paths = SearchPaths {
            config_dir: dir.join("user"),
            working_dir: dir.join("project"),
        };
        let config = Config::load(&paths, &mut modes);
        assert!(config.fatal.is_none(), "{:?}", config.fatal);
        assert_eq!(config.mode.as_deref(), Some("auto"), "workspace wins");
        assert_eq!(config.sandbox.mode, SandboxMode::Required);
        assert_eq!(config.rules.rules.len(), 2);
        assert_eq!(config.sources.len(), 2);
        assert_eq!(selected_mode(&config, &modes).expect("mode"), "auto");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_broken_file_is_fatal_not_silently_ignored() {
        let dir = std::env::temp_dir().join(format!("guardrails-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = dir.join("guardrails");
        std::fs::create_dir_all(&user).expect("dir");
        std::fs::write(user.join("config.md"), "no frontmatter here").expect("write");
        let mut modes = ModeSet::builtins();
        let config = Config::load(
            &SearchPaths {
                config_dir: dir.clone(),
                working_dir: dir.clone(),
            },
            &mut modes,
        );
        let fatal = config.fatal.expect("fatal");
        assert!(fatal.contains("config.md"), "{fatal}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn relative_and_home_patterns_become_absolute() {
        assert_eq!(
            resolve_pattern("src/**", &workspace()),
            "/work/project/src/**"
        );
        assert_eq!(resolve_pattern("/tmp/**", &workspace()), "/tmp/**");
        assert_eq!(
            resolve_pattern("../shared/**", &workspace()),
            "/work/shared/**"
        );
        let home = std::env::var("HOME").unwrap_or_default();
        if !home.is_empty() {
            assert_eq!(
                resolve_pattern("~/.ssh/**", &workspace()),
                format!("{home}/.ssh/**")
            );
        }
    }

    #[test]
    fn an_unknown_mode_is_reported_with_the_available_names() {
        let config = Config {
            mode: Some("nope".into()),
            ..Config::default()
        };
        let error = selected_mode(&config, &ModeSet::builtins()).expect_err("unknown");
        assert!(error.to_string().contains("nope"), "{error}");
        assert!(error.to_string().contains("auto"), "{error}");
    }

    #[test]
    fn an_invalid_decision_in_a_list_is_fatal() {
        let mut config = Config::default();
        config.apply(
            &BTreeMap::from([
                ("commands".to_string(), serde_json::json!({"maybe": ["ls"]})),
                ("mode".to_string(), Value::String("auto".into())),
            ]),
            "user",
            Path::new("/tmp/config.md"),
            &workspace(),
        );
        assert!(config.fatal.is_some());
    }
}
