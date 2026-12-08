//! Errors returned by the public commands.

use serde::{Deserialize, Serialize};

use crate::api::extension::{ExtensionError, FrontendError};
use crate::api::model::ModelId;
use crate::api::provider::ProviderError;

/// A command the harness could not complete.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum HarnessError {
    /// A run is already active; use `steer`/`follow_up` or wait for idle.
    #[error("agent is already processing a run")]
    AlreadyRunning,
    /// No model is selected, so no request can be built.
    #[error("no model selected")]
    NoModel,
    /// The requested model is not in any registered provider's catalog.
    #[error("unknown model: {0}")]
    UnknownModel(ModelId),
    /// The provider that owns the selected model is gone.
    #[error("provider not registered: {0}")]
    NoProvider(String),
    /// `continue` was called with an assistant tail and empty queues.
    #[error("cannot continue from an assistant message")]
    ContinueFromAssistant,
    /// `continue` was called with no conversation to continue.
    #[error("no messages to continue from")]
    NothingToContinue,
    /// A provider failed before the request started.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// The extension system rejected an operation.
    #[error(transparent)]
    Extension(#[from] ExtensionError),
    /// The skill subsystem rejected an operation.
    #[error(transparent)]
    Skill(#[from] crate::api::skills::SkillError),
    /// No command answers to that name.
    #[error("unknown command `/{0}`")]
    UnknownCommand(String),
    /// Context compaction failed; the previous context is still in use.
    #[error(transparent)]
    Compaction(#[from] crate::api::compaction::CompactionError),
    /// The skills marketplace failed.
    #[error(transparent)]
    Marketplace(#[from] crate::api::marketplace::MarketplaceError),
    /// A frontend failed.
    #[error(transparent)]
    Frontend(#[from] FrontendError),
    /// A user interaction was refused or cannot be presented.
    #[error(transparent)]
    Interaction(#[from] crate::api::interaction::InteractionError),
    /// The run was cancelled.
    #[error("run cancelled")]
    Cancelled,
    /// A message-only failure.
    #[error("{0}")]
    Message(String),
    /// An invariant of the runtime was violated.
    #[error("internal error: {0}")]
    Internal(String),
}
