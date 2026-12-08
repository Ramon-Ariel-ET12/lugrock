//! Slash commands as a capability.
//!
//! A command is a named action a user can run from the prompt line (`/reload`,
//! `/skills …`). Commands are extensions in the same sense as tools: the runtime
//! holds a registry, an extension registers one, and a frontend only parses the
//! line and renders the outcome. The harness itself contributes the commands that
//! need runtime access (the lifecycle, the tool list, the skill marketplace, the
//! request dump); anything else can add its own without touching a frontend.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::api::extension::{CommandApi, FrontendApi};
use crate::api::marketplace::InstallScope;

/// What a command is, for `/help` and completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDescriptor {
    /// Canonical name without the slash (`reload`).
    pub name: String,
    /// Other names that reach the same command (`q` for `quit`).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// One line shown in `/help` and in the completion list.
    pub summary: String,
    /// Usage row, when the command needs more than its name.
    pub usage: Option<String>,
    /// What goes after the name, for completion.
    pub argument_hint: Option<String>,
    /// Extra lines `/help` prints under the command (subcommands, examples).
    #[serde(default)]
    pub details: Vec<String>,
}

impl CommandDescriptor {
    /// A command described by its name and one-line summary.
    #[must_use]
    pub fn new(name: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            summary: summary.into(),
            usage: None,
            argument_hint: None,
            details: Vec::new(),
        }
    }

    /// Adds an alias.
    #[must_use]
    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.aliases.push(alias.into());
        self
    }

    /// Adds aliases.
    #[must_use]
    pub fn with_aliases(mut self, aliases: &[&str]) -> Self {
        self.aliases
            .extend(aliases.iter().map(|alias| (*alias).to_string()));
        self
    }

    /// Sets the usage row.
    #[must_use]
    pub fn with_usage(mut self, usage: impl Into<String>) -> Self {
        self.usage = Some(usage.into());
        self
    }

    /// Sets the argument hint used by completion.
    #[must_use]
    pub fn with_argument_hint(mut self, hint: impl Into<String>) -> Self {
        self.argument_hint = Some(hint.into());
        self
    }

    /// Adds an extra `/help` line.
    #[must_use]
    pub fn with_details(mut self, details: &[&str]) -> Self {
        self.details
            .extend(details.iter().map(|line| (*line).to_string()));
        self
    }

    /// The row `/help` prints: usage or the slash name, then the summary.
    #[must_use]
    pub fn help_line(&self) -> String {
        let usage = self
            .usage
            .clone()
            .unwrap_or_else(|| format!("/{}", self.name));
        format!("{usage:<28} {}", self.summary)
    }

    /// True when `name` (without a slash) reaches this command.
    #[must_use]
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|alias| alias == name)
    }
}

/// Arguments of one invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandArgs {
    raw: String,
    tokens: Vec<String>,
}

impl CommandArgs {
    /// Parses the text after the command name.
    #[must_use]
    pub fn parse(raw: impl Into<String>) -> Self {
        let raw = raw.into();
        let tokens = tokenize(&raw);
        Self { raw, tokens }
    }

    /// The text exactly as typed after the name.
    #[must_use]
    pub fn raw(&self) -> &str {
        self.raw.trim()
    }

    /// The whitespace-separated tokens.
    #[must_use]
    pub fn tokens(&self) -> &[String] {
        &self.tokens
    }

    /// The first token, if any.
    #[must_use]
    pub fn first(&self) -> Option<&str> {
        self.tokens.first().map(String::as_str)
    }

    /// Tokens from `index` on, joined by one space.
    #[must_use]
    pub fn rest_from(&self, index: usize) -> String {
        self.tokens
            .iter()
            .skip(index)
            .cloned()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// True when nothing was passed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        if quote == Some(ch) {
            quote = None;
        } else if quote.is_some() {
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

/// Everything a command may use while it runs.
#[derive(Clone)]
pub struct CommandContext {
    /// What a command may do: state, skills, marketplace, compaction, reload.
    ///
    /// Deliberately not the whole [`crate::api::FrontendApi`]: a command does not
    /// start runs, answer interactions or change the model, and handing it the
    /// full interface let a `/help` reach every capability.
    pub api: Arc<dyn CommandApi + Send + Sync>,
    /// The frontend's full interface, when the composition layer provides it.
    ///
    /// A command built by the application itself (`/model`, `/mode`) may need to
    /// change the model or open a picker, which the command slice deliberately
    /// withholds. Taking it from here is an explicit request for that authority
    /// rather than an accidental one: `None` means the command is running against
    /// the narrow surface only.
    pub frontend: Option<Arc<dyn FrontendApi + Send + Sync>>,
    /// Arguments after the command name.
    pub args: CommandArgs,
    /// Cancelled when the harness shuts down.
    pub cancel: CancellationToken,
    /// Scope a marketplace install should use, when the composition layer set one.
    pub install_scope: Option<InstallScope>,
    /// Directory for commands that write files (`/context`).
    pub export_dir: Option<PathBuf>,
    /// The name the user actually typed, when it differs from the descriptor's
    /// primary name (an alias such as `/resume` for `/session`).
    ///
    /// A command uses it only to vary a default action, never its identity: the
    /// aliases still resolve to one descriptor and one execution path.
    pub invoked_as: Option<String>,
}

impl std::fmt::Debug for CommandContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandContext")
            .field("args", &self.args)
            .field("has_frontend", &self.frontend.is_some())
            .field("install_scope", &self.install_scope)
            .field("export_dir", &self.export_dir)
            .finish_non_exhaustive()
    }
}

impl CommandContext {
    /// Scope for a marketplace install: the configured one, else the working
    /// directory the frontend was started in.
    #[must_use]
    pub fn scope(&self) -> Option<InstallScope> {
        self.install_scope.clone()
    }
}

/// What a command asks the frontend to do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    /// Lines to append to the transcript.
    #[serde(default)]
    pub notices: Vec<String>,
    /// A failure to show instead of the notices.
    pub error: Option<String>,
    /// A prompt to submit as if the user had typed it (after the notices).
    pub prompt: Option<String>,
    /// Ask the frontend to close.
    #[serde(default)]
    pub quit: bool,
}

impl CommandOutcome {
    /// One notice.
    #[must_use]
    pub fn notice(text: impl Into<String>) -> Self {
        Self {
            notices: vec![text.into()],
            ..Self::default()
        }
    }

    /// Several notices.
    #[must_use]
    pub fn notices(lines: Vec<String>) -> Self {
        Self {
            notices: lines,
            ..Self::default()
        }
    }

    /// A failure.
    #[must_use]
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            error: Some(text.into()),
            ..Self::default()
        }
    }

    /// A prompt to submit.
    #[must_use]
    pub fn prompt(text: impl Into<String>) -> Self {
        Self {
            prompt: Some(text.into()),
            ..Self::default()
        }
    }

    /// Ask to close.
    #[must_use]
    pub fn quit() -> Self {
        Self {
            quit: true,
            ..Self::default()
        }
    }

    /// Adds one notice.
    #[must_use]
    pub fn with_notice(mut self, text: impl Into<String>) -> Self {
        self.notices.push(text.into());
        self
    }

    /// True when the outcome says nothing at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.notices.is_empty() && self.error.is_none() && self.prompt.is_none() && !self.quit
    }
}

/// A slash command.
///
/// Commands are registered like tools: through
/// [`crate::api::ExtensionContext::register_command`], or by the harness itself for
/// the built-ins. A failing command is reported, never fatal.
#[async_trait]
pub trait Command: Send + Sync {
    /// Name, aliases and the text `/help` shows.
    fn descriptor(&self) -> CommandDescriptor;

    /// Runs the command. Errors are returned as [`CommandOutcome::error`] so a
    /// frontend can show them without unwinding.
    async fn execute(&self, context: CommandContext) -> CommandOutcome;
}

/// Commands by name, for a frontend that only holds descriptors.
#[must_use]
pub fn index(commands: &[CommandDescriptor]) -> BTreeMap<String, CommandDescriptor> {
    let mut map = BTreeMap::new();
    for command in commands {
        map.insert(command.name.clone(), command.clone());
        for alias in &command.aliases {
            map.insert(alias.clone(), command.clone());
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_keep_the_raw_text_and_split_tokens() {
        let args = CommandArgs::parse(" search   pdf ascii ");
        assert_eq!(args.raw(), "search   pdf ascii");
        assert_eq!(args.tokens(), ["search", "pdf", "ascii"]);
        assert_eq!(args.first(), Some("search"));
        assert_eq!(args.rest_from(1), "pdf ascii");
        assert!(!args.is_empty());
        assert!(CommandArgs::parse("   ").is_empty());
    }

    #[test]
    fn quoted_arguments_survive_as_one_token() {
        let args = CommandArgs::parse("info \"two words\"");
        assert_eq!(args.tokens(), ["info", "two words"]);
    }

    #[test]
    fn a_descriptor_answers_to_its_aliases() {
        let descriptor = CommandDescriptor::new("quit", "leave")
            .with_aliases(&["q", "exit"])
            .with_usage("/quit");
        assert!(descriptor.answers_to("quit"));
        assert!(descriptor.answers_to("q"));
        assert!(!descriptor.answers_to("reload"));
        assert!(descriptor.help_line().starts_with("/quit"));
    }

    #[test]
    fn outcomes_carry_notices_errors_prompts_and_quit() {
        let outcome = CommandOutcome::notice("one").with_notice("two");
        assert_eq!(outcome.notices.len(), 2);
        assert!(!outcome.is_empty());
        assert!(CommandOutcome::quit().quit);
        assert_eq!(CommandOutcome::error("bad").error.as_deref(), Some("bad"));
        assert!(CommandOutcome::default().is_empty());
    }

    #[test]
    fn the_index_maps_aliases_to_their_command() {
        let commands = vec![CommandDescriptor::new("reload", "r").with_alias("re")];
        let map = index(&commands);
        assert_eq!(map.get("reload").map(|c| c.name.as_str()), Some("reload"));
        assert_eq!(map.get("re").map(|c| c.name.as_str()), Some("reload"));
    }
}
