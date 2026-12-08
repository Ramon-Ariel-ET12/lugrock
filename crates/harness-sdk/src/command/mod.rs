//! Building a slash command.
//!
//! A command gets a [`CommandContext`] with the runtime's read-only
//! [`CommandApi`] surface, the parsed arguments and a cancellation token. It
//! returns a [`CommandOutcome`]; a failing command is reported, never fatal.
//!
//! Aliases belong on the descriptor ([`CommandDescriptor::with_alias`]); the
//! registry indexes them to the same command object, so there is no second
//! execution path.

pub use harness_core::api::{
    Command, CommandApi, CommandArgs, CommandContext, CommandDescriptor, CommandOutcome,
    FrontendApi, InteractionAnswer, InteractionBody, InteractionHost, InteractionOutcome,
    InteractionRequest, ModeInfo,
};
