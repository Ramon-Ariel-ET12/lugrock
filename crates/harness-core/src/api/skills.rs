//! Agent Skills: packages of instructions, scripts and resources.
//!
//! A skill is a directory with a required `SKILL.md` (YAML frontmatter plus the
//! primary instructions) and optional `scripts/`, `references/`, `assets/`,
//! `examples/` and `agents/` trees. This module holds the *contract*: names,
//! metadata, descriptors, argument rendering, slash-command parsing, errors and
//! the extension hook for contributing skills.
//!
//! Discovery, loading, activation and resource resolution live in the runtime.
//! Paths are therefore part of the contract (a descriptor names its root so a
//! frontend can show it), but nothing here touches the filesystem.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Longest accepted skill name.
pub const MAX_SKILL_NAME: usize = 64;

/// Default number of characters of instructions a skill may contribute.
pub const DEFAULT_MAX_INSTRUCTIONS: usize = 32 * 1024;

/// Required entry file of a skill package.
pub const SKILL_FILE: &str = "SKILL.md";

/// Prefix that marks a skill invocation on the prompt line.
pub const SKILL_COMMAND_PREFIX: &str = "/skill:";

/// A validated skill name.
///
/// The name is the package identity: it must match the directory it was
/// discovered in, it is what `/skill:<name>` accepts, and it is what the model
/// passes to the `skill` tool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SkillName(String);

impl SkillName {
    /// Validates and wraps a name.
    ///
    /// Names are lowercase alphanumeric with `-`, `_` and `.`, at most
    /// [`MAX_SKILL_NAME`] characters. Uppercase input is rejected rather than
    /// normalised, so two packages cannot collapse into one name.
    pub fn new(name: impl Into<String>) -> Result<Self, SkillError> {
        let name = name.into();
        let invalid = |reason: &str| SkillError::InvalidName {
            name: name.clone(),
            reason: reason.to_string(),
        };
        if name.is_empty() {
            return Err(invalid("a skill name must not be empty"));
        }
        if name.chars().count() > MAX_SKILL_NAME {
            return Err(invalid("the name is longer than 64 characters"));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        {
            return Err(invalid(
                "use lowercase letters, digits, `-`, `_` or `.` only",
            ));
        }
        if name.starts_with(['-', '.']) || name.ends_with(['-', '.']) {
            return Err(invalid("the name must not start or end with `-` or `.`"));
        }
        Ok(Self(name))
    }

    /// The name as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SkillName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a skill came from. The rank decides which package wins a name clash.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillSource {
    /// Shipped with the host system.
    System,
    /// The user's own skills.
    User,
    /// The project being worked on; the most specific filesystem level wins.
    Project,
    /// Contributed by an extension.
    Extension {
        /// Extension id that contributed the skill.
        id: String,
    },
    /// Defined in memory by an extension, with no directory.
    Inline {
        /// Extension id that contributed the skill.
        id: String,
    },
}

impl SkillSource {
    /// Precedence: a project skill overrides a user skill, a user skill
    /// overrides a system skill, and an extension contribution is the most
    /// explicit choice of all.
    #[must_use]
    pub fn rank(&self) -> u8 {
        match self {
            Self::System => 0,
            Self::User => 1,
            Self::Project => 2,
            Self::Extension { .. } => 3,
            Self::Inline { .. } => 4,
        }
    }

    /// Short label for interfaces.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::System => "system".to_string(),
            Self::User => "user".to_string(),
            Self::Project => "project".to_string(),
            Self::Extension { id } => format!("extension:{id}"),
            Self::Inline { id } => format!("inline:{id}"),
        }
    }
}

impl fmt::Display for SkillSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

/// Parsed `SKILL.md` metadata.
///
/// Standard keys are typed; every key this crate does not know is preserved in
/// [`SkillMetadata::extra`] so a vendor-specific field never makes a package
/// unreadable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillMetadata {
    /// Package name.
    pub name: SkillName,
    /// One-line description used for the index and automatic invocation.
    pub description: String,
    /// License identifier or text.
    pub license: Option<String>,
    /// Compatibility notes, for example a required harness version.
    pub compatibility: Option<String>,
    /// Free-form metadata map from the frontmatter.
    pub metadata: BTreeMap<String, Value>,
    /// Tools the skill declares it needs (advisory, see [`SkillDescriptor`]).
    pub allowed_tools: Vec<String>,
    /// Whether `/skill:<name>` may invoke this skill.
    pub user_invocable: bool,
    /// Whether the model may activate this skill on its own.
    pub disable_model_invocation: bool,
    /// Hint shown for the arguments, for example `[file] [topic]`.
    pub argument_hint: Option<String>,
    /// Package version.
    pub version: Option<String>,
    /// Frontmatter keys this harness does not interpret, preserved verbatim.
    pub extra: BTreeMap<String, Value>,
}

impl SkillMetadata {
    /// Creates metadata with the two required fields.
    #[must_use]
    pub fn new(name: SkillName, description: impl Into<String>) -> Self {
        Self {
            name,
            description: description.into(),
            license: None,
            compatibility: None,
            metadata: BTreeMap::new(),
            allowed_tools: Vec::new(),
            user_invocable: true,
            disable_model_invocation: false,
            argument_hint: None,
            version: None,
            extra: BTreeMap::new(),
        }
    }
}

/// Optional trees of a package, as relative paths inside the skill root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResources {
    /// Files under `scripts/`.
    pub scripts: Vec<String>,
    /// Files under `references/`.
    pub references: Vec<String>,
    /// Files under `assets/`.
    pub assets: Vec<String>,
    /// Files under `examples/`.
    pub examples: Vec<String>,
    /// Files under `agents/`.
    pub agents: Vec<String>,
    /// Files anywhere else in the package.
    pub other: Vec<String>,
    /// Total size of the resource files.
    pub bytes: u64,
}

impl SkillResources {
    /// Every resource path, in a stable order.
    #[must_use]
    pub fn all(&self) -> Vec<&str> {
        self.scripts
            .iter()
            .chain(&self.references)
            .chain(&self.assets)
            .chain(&self.examples)
            .chain(&self.agents)
            .chain(&self.other)
            .map(String::as_str)
            .collect()
    }

    /// Number of resource files.
    #[must_use]
    pub fn count(&self) -> usize {
        self.all().len()
    }

    /// True when the package carries no resource files.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// One-line summary such as `2 scripts, 3 references`.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (label, files) in [
            ("script", &self.scripts),
            ("reference", &self.references),
            ("asset", &self.assets),
            ("example", &self.examples),
            ("agent", &self.agents),
            ("file", &self.other),
        ] {
            if !files.is_empty() {
                let plural = if files.len() == 1 { "" } else { "s" };
                parts.push(format!("{} {label}{plural}", files.len()));
            }
        }
        if parts.is_empty() {
            "no resources".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Everything discovery learned about one package without loading its body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillDescriptor {
    /// Parsed metadata.
    pub metadata: SkillMetadata,
    /// Where the package came from.
    pub source: SkillSource,
    /// Root directory, `None` for inline skills.
    pub root: Option<PathBuf>,
    /// The `SKILL.md` that was read, `None` for inline skills.
    pub entry: Option<PathBuf>,
    /// Size of `SKILL.md`, for context budgeting.
    pub instructions_bytes: u64,
    /// Resource index.
    pub resources: SkillResources,
    /// Non-fatal problems found while loading (unknown keys are not problems).
    pub diagnostics: Vec<String>,
    /// Another package with the same name that this one shadows.
    pub shadowed: Vec<SkillSource>,
}

impl SkillDescriptor {
    /// Name of the skill.
    #[must_use]
    pub fn name(&self) -> &SkillName {
        &self.metadata.name
    }

    /// Description of the skill.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.metadata.description
    }

    /// True when the model may activate this skill by itself.
    #[must_use]
    pub fn model_invocable(&self) -> bool {
        !self.metadata.disable_model_invocation
    }

    /// Compact state projection for snapshots and interfaces.
    #[must_use]
    pub fn state(&self, active: Option<&SkillActivationState>) -> SkillState {
        SkillState {
            name: self.metadata.name.clone(),
            description: self.metadata.description.clone(),
            source: self.source.clone(),
            user_invocable: self.metadata.user_invocable,
            disable_model_invocation: self.metadata.disable_model_invocation,
            allowed_tools: self.metadata.allowed_tools.clone(),
            argument_hint: self.metadata.argument_hint.clone(),
            license: self.metadata.license.clone(),
            compatibility: self.metadata.compatibility.clone(),
            root: self.root.clone(),
            instructions_bytes: self.instructions_bytes,
            resources: self.resources.clone(),
            diagnostics: self.diagnostics.clone(),
            active: active.is_some(),
            arguments: active.map(|state| state.arguments.clone()),
            active_chars: active.map_or(0, |state| state.chars),
        }
    }
}

/// Recorded activation of one skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillActivationState {
    /// Raw arguments the skill was invoked with.
    pub arguments: String,
    /// Characters of instructions the activation contributed.
    pub chars: usize,
    /// Monotonic activation counter, used to order several active skills.
    pub sequence: u64,
}

/// Public state of one skill, for interfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillState {
    /// Name.
    pub name: SkillName,
    /// Description.
    pub description: String,
    /// Where it came from.
    pub source: SkillSource,
    /// Whether `/skill:<name>` may invoke it.
    pub user_invocable: bool,
    /// Whether the model may activate it on its own.
    pub disable_model_invocation: bool,
    /// Declared tools.
    pub allowed_tools: Vec<String>,
    /// Argument hint.
    pub argument_hint: Option<String>,
    /// License.
    pub license: Option<String>,
    /// Compatibility notes.
    pub compatibility: Option<String>,
    /// Root directory, `None` for inline skills.
    pub root: Option<PathBuf>,
    /// Size of the instructions file.
    pub instructions_bytes: u64,
    /// Resource index.
    pub resources: SkillResources,
    /// Non-fatal problems.
    pub diagnostics: Vec<String>,
    /// Whether the skill is currently activated.
    pub active: bool,
    /// Arguments of the current activation.
    pub arguments: Option<String>,
    /// Characters of instructions currently contributed.
    pub active_chars: usize,
}

impl SkillState {
    /// One line of the `/skills` listing.
    #[must_use]
    pub fn summary(&self) -> String {
        let marker = if self.active { "*" } else { " " };
        let source = self.source.label();
        format!(
            "{marker} {} [{source}] {}",
            self.name,
            first_line(&self.description)
        )
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 90 {
        line.chars().take(87).collect::<String>() + "..."
    } else {
        line.to_string()
    }
}

/// The rendered result of activating a skill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillActivation {
    /// State of the skill right after activation.
    pub skill: SkillState,
    /// Instructions with arguments substituted; ready to hand to the model.
    pub instructions: String,
    /// True when the skill was already active with the same arguments, in which
    /// case the instructions were not contributed a second time.
    pub already_active: bool,
    /// Characters of instructions contributed by this activation.
    pub chars: usize,
}

/// One resource file read from a skill package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillResource {
    /// Path relative to the skill root, as accepted by the reader.
    pub path: String,
    /// File content.
    pub content: String,
    /// Number of bytes read.
    pub bytes: u64,
    /// True when the file was cut at the configured limit.
    pub truncated: bool,
}

/// Arguments of a skill invocation.
///
/// The raw text is always preserved. It is split into positional values and
/// `key=value` pairs, and templates may reference `$ARGUMENTS`, `$1`..`$9` and
/// `{{key}}`. A template without any placeholder gets the arguments appended, so
/// a skill that never used a placeholder still receives them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillArguments {
    /// Untrimmed argument text after the command.
    pub raw: String,
    /// Positional tokens, in order.
    pub positional: Vec<String>,
    /// `key=value` tokens.
    pub named: BTreeMap<String, String>,
}

impl SkillArguments {
    /// Parses argument text. Quoted tokens keep their spaces.
    #[must_use]
    pub fn parse(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let mut positional = Vec::new();
        let mut named = BTreeMap::new();
        for token in tokenize(&raw) {
            match token.split_once('=') {
                Some((key, value)) if is_argument_key(key) => {
                    named.insert(key.to_string(), value.to_string());
                }
                _ => positional.push(token),
            }
        }
        Self {
            raw,
            positional,
            named,
        }
    }

    /// True when the invocation carried no arguments.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.raw.trim().is_empty()
    }

    /// Renders the arguments into a template.
    #[must_use]
    pub fn render(&self, template: &str) -> String {
        let mut out = String::with_capacity(template.len() + self.raw.len());
        // A template that mentions a placeholder owns where the arguments go,
        // even when the value it names is missing; only a template with no
        // placeholder at all gets them appended.
        let mut has_placeholder = false;
        let mut chars = template.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            if ch != '$' {
                out.push(ch);
                continue;
            }
            let rest = &template[index + 1..];
            if rest.starts_with("ARGUMENTS") {
                for _ in 0.."ARGUMENTS".chars().count() {
                    chars.next();
                }
                out.push_str(self.raw.trim());
                has_placeholder = true;
                continue;
            }
            // `$1`..`$9` and `${1}`.
            let digit = if let Some(stripped) = rest.strip_prefix('{') {
                let mut iter = stripped.chars();
                let first = iter.next();
                let second = iter.next();
                match first {
                    Some(d) if d.is_ascii_digit() && second == Some('}') => {
                        // Consume `{`, the digit and `}`; the `$` is already past.
                        chars.next();
                        chars.next();
                        chars.next();
                        Some(d)
                    }
                    _ => None,
                }
            } else {
                rest.chars().next().filter(char::is_ascii_digit)
            };
            if let Some(digit) = digit {
                if !rest.starts_with('{') {
                    chars.next();
                }
                has_placeholder = true;
                let position = digit.to_digit(10).unwrap_or(0) as usize;
                if let Some(value) = self.positional.get(position.saturating_sub(1)) {
                    out.push_str(value);
                }
                continue;
            }
            out.push(ch);
        }
        if !self.named.is_empty() {
            let substituted = substitute_named(&out, &self.named);
            if substituted != out {
                has_placeholder = true;
            }
            out = substituted;
        }
        if !has_placeholder && !self.is_empty() {
            out.push_str("\n\nArguments: ");
            out.push_str(self.raw.trim());
        }
        out
    }
}

fn is_argument_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn substitute_named(template: &str, named: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let key = after[..end].trim();
        if let Some(value) = named.get(key) {
            out.push_str(value);
        } else {
            out.push_str("{{");
            out.push_str(key);
            out.push_str("}}");
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
            // Inside quotes everything is literal, including spaces.
            current.push(ch);
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// A parsed `/skill:<name> [arguments]` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCommand {
    /// Requested skill name.
    pub name: SkillName,
    /// Arguments after the name.
    pub arguments: SkillArguments,
}

/// Parses a prompt line as a skill invocation.
///
/// Returns `None` for anything that is not a `/skill:` line, so a frontend can
/// fall back to its own commands. A `/skill:` line with an unusable name is
/// reported as an error instead of being sent to the model.
pub fn parse_skill_command(input: &str) -> Option<Result<SkillCommand, SkillError>> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix(SKILL_COMMAND_PREFIX)?;
    let (name, arguments) = match rest.find(char::is_whitespace) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    Some(SkillName::new(name).map(|name| SkillCommand {
        name,
        arguments: SkillArguments::parse(arguments.trim()),
    }))
}

/// A directory the runtime should scan for skills.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillRoot {
    /// Directory containing one subdirectory per skill.
    pub path: PathBuf,
    /// Source attributed to every skill found there.
    pub source: SkillSource,
    /// True when a missing directory is an error; discovery otherwise skips it.
    pub required: bool,
}

impl SkillRoot {
    /// A root whose absence is not an error.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, source: SkillSource) -> Self {
        Self {
            path: path.into(),
            source,
            required: false,
        }
    }

    /// Marks the root as required.
    #[must_use]
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }
}

/// A skill an extension contributes from memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InlineSkill {
    /// Metadata, as if it came from frontmatter.
    pub metadata: SkillMetadata,
    /// Instructions, as if they were the body of `SKILL.md`.
    pub instructions: String,
    /// Extra resources by relative path.
    pub resources: BTreeMap<String, String>,
}

impl InlineSkill {
    /// Creates an inline skill.
    #[must_use]
    pub fn new(metadata: SkillMetadata, instructions: impl Into<String>) -> Self {
        Self {
            metadata,
            instructions: instructions.into(),
            resources: BTreeMap::new(),
        }
    }
}

/// Skills an extension contributes.
///
/// Roots are scanned exactly like composition-supplied roots; inline skills need
/// no filesystem at all. The runtime re-reads both on reload.
pub trait SkillProvider: Send + Sync {
    /// Identifier of the contributing extension, used as the source label.
    fn id(&self) -> String;

    /// Directories to scan, normally registered under `source`.
    fn roots(&self, source: &SkillSource) -> Vec<SkillRoot> {
        let _ = source;
        Vec::new()
    }

    /// Skills defined in memory.
    fn skills(&self) -> Vec<InlineSkill> {
        Vec::new()
    }
}

/// Lifecycle of a skill, as announced on the event bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillEventKind {
    /// Discovery found the skill.
    Discovered,
    /// The skill was activated.
    Activated,
    /// The skill was deactivated.
    Deactivated,
    /// Discovery was re-run; `detail` describes what changed.
    Reloaded,
    /// Discovery or activation rejected the package.
    Failed,
}

impl SkillEventKind {
    /// Stable name for logs and interfaces.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Activated => "activated",
            Self::Deactivated => "deactivated",
            Self::Reloaded => "reloaded",
            Self::Failed => "failed",
        }
    }
}

/// One skill lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEvent {
    /// Skill name, or the directory name when the package was rejected.
    pub name: String,
    /// What happened.
    pub kind: SkillEventKind,
    /// Source, when known.
    pub source: Option<String>,
    /// Extra detail, typically an error or an argument summary.
    pub detail: Option<String>,
}

impl SkillEvent {
    /// Creates an event.
    #[must_use]
    pub fn new(name: impl Into<String>, kind: SkillEventKind) -> Self {
        Self {
            name: name.into(),
            kind,
            source: None,
            detail: None,
        }
    }

    /// Attaches a source label.
    #[must_use]
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Attaches detail text.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

/// Skill subsystem failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SkillError {
    /// The name does not satisfy the package format.
    #[error("invalid skill name `{name}`: {reason}")]
    InvalidName {
        /// Rejected name.
        name: String,
        /// Why it was rejected.
        reason: String,
    },
    /// No skill with that name is known.
    #[error("unknown skill: {name}")]
    Unknown {
        /// Requested name.
        name: String,
    },
    /// The skill exists but the user may not invoke it.
    #[error("skill `{name}` is not user-invocable")]
    NotUserInvocable {
        /// Skill name.
        name: String,
    },
    /// The skill exists but the model may not activate it by itself.
    #[error("skill `{name}` has model invocation disabled")]
    NotModelInvocable {
        /// Skill name.
        name: String,
    },
    /// The package is unusable.
    #[error("invalid skill package `{name}`: {reason}")]
    InvalidPackage {
        /// Directory or skill name.
        name: String,
        /// Why it was rejected.
        reason: String,
    },
    /// A resource path does not exist in the package.
    #[error("skill `{name}` has no resource `{path}`")]
    ResourceNotFound {
        /// Skill name.
        name: String,
        /// Requested path.
        path: String,
    },
    /// A resource path escaped the package or is not readable.
    #[error("resource `{path}` refused: {reason}")]
    ResourceDenied {
        /// Requested path.
        path: String,
        /// Why it was refused.
        reason: String,
    },
    /// A context budget would be exceeded.
    #[error("skill `{name}` exceeds {limit}: {detail}")]
    Limit {
        /// Skill name.
        name: String,
        /// Which budget.
        limit: String,
        /// What happened.
        detail: String,
    },
    /// The subsystem is not configured in this harness.
    #[error("skills are not enabled in this harness")]
    Disabled,
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated_not_normalised() {
        assert!(SkillName::new("pdf-tools").is_ok());
        assert!(SkillName::new("a.b_c-1").is_ok());
        assert!(SkillName::new("Pdf").is_err(), "uppercase is rejected");
        assert!(SkillName::new("").is_err());
        assert!(SkillName::new("-leading").is_err());
        assert!(SkillName::new("trailing-").is_err());
        assert!(SkillName::new("has space").is_err());
        assert!(SkillName::new("x".repeat(65)).is_err());
    }

    #[test]
    fn arguments_fill_positional_and_named_placeholders() {
        let args = SkillArguments::parse("report.pdf topic=security");
        assert_eq!(args.positional, vec!["report.pdf"]);
        assert_eq!(
            args.named.get("topic").map(String::as_str),
            Some("security")
        );
        assert_eq!(
            args.render("Read $1 about {{topic}}."),
            "Read report.pdf about security."
        );
        assert_eq!(
            args.render("All: $ARGUMENTS"),
            "All: report.pdf topic=security"
        );
        assert_eq!(args.render("Second ${2}"), "Second ");
    }

    #[test]
    fn arguments_are_appended_when_the_template_has_no_placeholder() {
        let rendered = SkillArguments::parse("fix the tests").render("Be careful.");
        assert_eq!(rendered, "Be careful.\n\nArguments: fix the tests");
        assert_eq!(SkillArguments::parse("").render("Body"), "Body");
    }

    #[test]
    fn quoted_arguments_keep_their_spaces() {
        let args = SkillArguments::parse("--flag \"two words\"");
        assert_eq!(args.positional, vec!["--flag", "two words"]);
        assert_eq!(args.render("$2"), "two words");
    }

    #[test]
    fn the_command_prefix_is_parsed_and_other_lines_ignored() {
        assert_eq!(parse_skill_command("/reload"), None);
        let command = parse_skill_command("/skill:pdf-tools a b")
            .expect("a skill line")
            .expect("a valid name");
        assert_eq!(command.name.as_str(), "pdf-tools");
        assert_eq!(command.arguments.positional, vec!["a", "b"]);
        let bad = parse_skill_command("/skill:Bad Name").expect("a skill line");
        assert!(matches!(bad, Err(SkillError::InvalidName { .. })));
    }

    #[test]
    fn sources_rank_from_system_to_inline() {
        assert!(SkillSource::Project.rank() > SkillSource::User.rank());
        assert!(SkillSource::User.rank() > SkillSource::System.rank());
        assert!(SkillSource::Extension { id: "x".into() }.rank() > SkillSource::Project.rank());
        assert_eq!(SkillSource::Project.label(), "project");
    }
}
