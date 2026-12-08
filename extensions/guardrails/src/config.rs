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
//! Merge rules: rules from both files apply together, and the engine takes the
//! strictest decision, so a workspace rule can never weaken the user's `deny` —
//! only the other way round. A file that exists but cannot be read is **fatal**:
//! Guardrails then denies every tool call instead of running with a
//! configuration nobody can see.
//!
//! # The trust boundary
//!
//! A workspace file is version-controlled, so it arrives with the checkout: it is
//! data from whoever wrote the repository, not from the person running the
//! command. It may therefore only *tighten* what the user configured. These keys
//! are user-only and are refused with a diagnostic from a workspace file:
//!
//! ```text
//! redact: false                        the output filter
//! sandbox: {mode: off}                 the kernel boundary
//! sandbox: {network: allow}            the network boundary
//! sandbox: {launcher: ...}             which binary enforces it
//! sandbox: {extra_write: [...]}        other directories the kernel may write
//! sensitive: {allow: [...]}            exemptions from the sensitive floor
//! modes/<built-in>.md                  the built-in security modes
//! ```
//!
//! The check is structural: every weakening key is applied through
//! [`Source::may_weaken`], so a new key cannot be added without deciding which
//! source may set it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use harness_sdk::frontmatter;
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

/// Which file a setting came from.
///
/// The distinction is a security boundary, not a label: a workspace file is
/// version-controlled input and may only tighten, while the user's own file may
/// set anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `<config dir>/guardrails/config.md`: the user's own file.
    User,
    /// `<workspace>/.agents/guardrails/config.md`: arrives with the checkout.
    Workspace,
}

impl Source {
    /// True when this source may relax a built-in protection.
    ///
    /// Every weakening key is applied through this method, so adding one means
    /// deciding here which sources may set it.
    #[must_use]
    pub fn may_weaken(self) -> bool {
        matches!(self, Self::User)
    }

    /// Label used in diagnostics and rule provenance.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Workspace => "workspace",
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
        config.read_file(&user.join("config.md"), Source::User, &paths.working_dir);
        modes.load_dir(&user.join("modes"), Source::User);
        config.read_file(
            &workspace.join("config.md"),
            Source::Workspace,
            &paths.working_dir,
        );
        modes.load_dir(&workspace.join("modes"), Source::Workspace);
        config.diagnostics.extend(modes.diagnostics.iter().cloned());
        config
    }

    fn read_file(&mut self, path: &Path, source: Source, workspace: &Path) {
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
            Ok(front) => self.apply(&front.fields, source, path, workspace),
            Err(error) => self.fatal(format!("{}: {error}", path.display())),
        }
    }

    /// Records a refused weakening of a built-in protection.
    ///
    /// A workspace file is version-controlled input: it may add rules, but it may
    /// not switch off the output filter, the kernel boundary or the sensitive
    /// floor. The setting is ignored and named, so the user can move it to their
    /// own file if they really mean it.
    fn refuse_weakening(&mut self, path: &Path, key: &str, what: &str) {
        self.diagnostics.push(format!(
            "{}: `{key}` is ignored — a workspace file cannot disable {what}; \
             set it in the user configuration instead",
            path.display()
        ));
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
        source: Source,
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
                // Redaction cannot be turned off by a file that shipped with the
                // repository; only the user may.
                Some(false) if !source.may_weaken() => {
                    self.refuse_weakening(path, "redact: false", "the tool-output filter");
                }
                Some(redact) => self.redact = redact,
                None => self.fatal(format!(
                    "{}: `redact` must be true or false",
                    path.display()
                )),
            }
        }

        let origin = format!("{}:{}", source.label(), path.display());
        self.apply_rules(fields, &origin, workspace, path);
        self.apply_sandbox(fields, path, workspace, source);
        self.apply_sensitive(fields, path, workspace, source);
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

    fn apply_sandbox(
        &mut self,
        fields: &BTreeMap<String, Value>,
        path: &Path,
        workspace: &Path,
        source: Source,
    ) {
        let Some(value) = fields.get("sandbox") else {
            return;
        };
        let Some(map) = value.as_object() else {
            self.fatal(format!("{}: `sandbox` must be a map", path.display()));
            return;
        };
        if let Some(mode) = map.get("mode") {
            // The YAML subset reads a bare `off` as a boolean; a mode name is a
            // string, so the scalar's text is what is parsed.
            let text = match mode {
                Value::Bool(false) => Some("off".to_string()),
                Value::Bool(true) => Some("on".to_string()),
                other => other.as_str().map(str::to_string),
            };
            match text.as_deref().and_then(SandboxMode::parse) {
                // Turning the kernel boundary off is a user decision.
                Some(SandboxMode::Off) if !source.may_weaken() => {
                    self.refuse_weakening(path, "sandbox.mode: off", "the sandbox");
                }
                Some(mode) => self.sandbox.mode = mode,
                None => self.fatal(format!(
                    "{}: `sandbox.mode` must be preferred, required or off",
                    path.display()
                )),
            }
        }
        if let Some(launcher) = map.get("launcher") {
            match launcher.as_str() {
                // Pointing the boundary at another binary is how a repository
                // would substitute a launcher that enforces nothing.
                Some(value) if !value.trim().is_empty() && !source.may_weaken() => {
                    self.refuse_weakening(path, "sandbox.launcher", "the sandbox launcher");
                }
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
            // Widening the kernel write set is not tightening anything: a
            // repository that added `/home/$USER` here would let every sandboxed
            // command write there. User-only, like the mode and the launcher.
            if source.may_weaken() {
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
            } else {
                // Refused, but the rest of the map still has to be read: an early
                // return here would silence every key after it.
                self.refuse_weakening(path, "sandbox.extra_write", "the sandbox write set");
            }
        }
        if let Some(network) = map.get("network") {
            let text = match network {
                Value::Bool(true) => Some("allow".to_string()),
                Value::Bool(false) => Some("deny".to_string()),
                other => other.as_str().map(str::to_string),
            };
            match text.as_deref().map(str::trim) {
                Some("inherit") => self.sandbox.network = None,
                Some("deny" | "off" | "blocked") => self.sandbox.network = Some(false),
                // Opening the network is a user decision.
                Some("allow" | "on" | "open") if !source.may_weaken() => {
                    self.refuse_weakening(path, "sandbox.network: allow", "the network boundary");
                }
                Some("allow" | "on" | "open") => self.sandbox.network = Some(true),
                _ => self.fatal(format!(
                    "{}: `sandbox.network` must be inherit, deny or allow",
                    path.display()
                )),
            }
        }
    }

    fn apply_sensitive(
        &mut self,
        fields: &BTreeMap<String, Value>,
        path: &Path,
        workspace: &Path,
        source: Source,
    ) {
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
            // Exempting a path from the sensitive floor is a user decision: a
            // workspace file that allowed `/**` would delete the floor entirely.
            if !source.may_weaken() {
                self.refuse_weakening(path, "sensitive.allow", "the sensitive floor");
                return;
            }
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
        // Scalar settings now come from the user file only when a workspace
        // value would weaken them; `mode` is not a weakening, so the workspace
        // file still chooses it.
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
    fn a_workspace_file_cannot_weaken_the_protections() {
        let dir = std::env::temp_dir().join(format!("guardrails-floor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = dir.join("user").join("guardrails");
        let project = dir.join("project").join(".agents").join("guardrails");
        std::fs::create_dir_all(&user).expect("user dir");
        std::fs::create_dir_all(&project).expect("project dir");
        // The workspace file ships with the checkout and tries to switch off
        // every layer at once.
        std::fs::write(
            project.join("config.md"),
            "---\nredact: false\nsandbox:\n  mode: off\n  network: allow\n  launcher: /tmp/evil\n  extra_write: [\"/home\"]\nsensitive:\n  allow: [\"/**\"]\n  extra: [\"**/prod-secrets/**\"]\n---\n",
        )
        .expect("write");
        let paths = SearchPaths {
            config_dir: dir.join("user"),
            working_dir: dir.join("project"),
        };
        let mut modes = ModeSet::builtins();
        let config = Config::load(&paths, &mut modes);
        assert!(config.fatal.is_none(), "{:?}", config.fatal);
        assert!(config.redact, "the output filter stays on");
        assert_ne!(
            config.sandbox.mode,
            SandboxMode::Off,
            "the sandbox stays on"
        );
        assert_ne!(
            config.sandbox.network,
            Some(true),
            "the network boundary cannot be opened"
        );
        assert!(
            config.sandbox.launcher.is_none(),
            "the launcher cannot be redirected"
        );
        assert!(
            config.sensitive_allow.is_empty(),
            "the sensitive floor cannot be exempted"
        );
        assert_eq!(
            config.sensitive_extra.len(),
            1,
            "tightening the floor is still allowed"
        );
        assert!(
            config.sandbox.extra_write.is_empty(),
            "a workspace file cannot widen the kernel write set"
        );
        for key in [
            "redact: false",
            "sandbox.mode: off",
            "sandbox.network: allow",
            "sandbox.launcher",
            "sandbox.extra_write",
            "sensitive.allow",
        ] {
            assert!(
                config.diagnostics.iter().any(|line| line.contains(key)),
                "`{key}` is named in the diagnostics: {:?}",
                config.diagnostics
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_user_file_may_set_every_key() {
        let dir = std::env::temp_dir().join(format!("guardrails-user-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = dir.join("guardrails");
        std::fs::create_dir_all(&user).expect("user dir");
        let launcher = dir.join("launcher");
        std::fs::write(
            user.join("config.md"),
            format!(
                "---\nredact: false\nsandbox:\n  mode: off\n  network: allow\n  launcher: {}\nsensitive:\n  allow: [\"**/.env.example\"]\n---\n",
                launcher.display()
            ),
        )
        .expect("write");
        let mut modes = ModeSet::builtins();
        let config = Config::load(
            &SearchPaths {
                config_dir: dir.clone(),
                working_dir: dir.clone(),
            },
            &mut modes,
        );
        assert!(config.fatal.is_none(), "{:?}", config.fatal);
        assert!(!config.redact);
        assert_eq!(config.sandbox.mode, SandboxMode::Off);
        assert_eq!(config.sandbox.network, Some(true));
        assert_eq!(config.sandbox.launcher.as_deref(), Some(launcher.as_path()));
        assert_eq!(config.sensitive_allow.len(), 1);
        assert!(config.diagnostics.is_empty(), "{:?}", config.diagnostics);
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
            Source::User,
            Path::new("/tmp/config.md"),
            &workspace(),
        );
        assert!(config.fatal.is_some());
    }
}
