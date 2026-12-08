//! Slash commands: the native set the harness registers, and the registry view a
//! frontend sees.
//!
//! The contract — [`crate::api::Command`], [`crate::api::CommandDescriptor`],
//! [`crate::api::CommandContext`], [`crate::api::CommandOutcome`] — lives in the
//! API module. [`builtins`] implements the native commands the engine owns:
//! `/compact`, `/settings`, `/session` (with `/resume` as an alias), `/reload`,
//! `/tools`, `/skills`, `/context`, `/clear`, `/rename` and `/quit`.
//!
//! An alias is a name on the same [`crate::api::CommandDescriptor`], never a
//! second command object: the registry indexes aliases to the same
//! implementation, so parsing and execution have exactly one path.

pub mod builtins;

pub use self::builtins::{
    ClearCommand, CompactCommand, ContextCommand, QuitCommand, ReloadCommand, RenameCommand,
    SessionCommand, SettingsCommand, SkillsCommand, ToolsCommand, builtin_commands,
};
