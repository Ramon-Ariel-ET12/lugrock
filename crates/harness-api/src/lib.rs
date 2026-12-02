//! Public contract of the agent harness.
//!
//! This crate contains types and traits only: state snapshots, the agent event
//! model, message and usage types, the provider contract, and the extension
//! contract. It performs no I/O and starts no runtime, so an external
//! extension can depend on it without pulling in the harness implementation.
//!
//! The runtime lives in `harness-core`. Providers and user interfaces are
//! external extensions; they implement [`Provider`] and [`Frontend`] and are
//! registered through [`ExtensionContext`].

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod commands;
mod content;
mod error;
mod events;
mod extension;
mod hooks;
mod ids;
mod marketplace;
mod message;
mod model;
mod provider;
mod skills;
mod thinking;
mod tools;
mod usage;

pub use commands::{
    Command, CommandArgs, CommandContext, CommandDescriptor, CommandOutcome,
    index as index_commands,
};
pub use content::{BlockKind, Content, ImageContent, TextContent, ThinkingContent, ToolCall};
pub use error::HarnessError;
pub use events::{
    AgentEvent, AgentSnapshot, AgentStatus, EventEnvelope, ExtensionEvent, ExtensionEventKind,
    HarnessEvent, PendingToolCall, QueueSnapshot, RunEndReason, Subscription,
};
pub use extension::{
    Capability, CapabilityKind, ExtensionConfig, ExtensionContext, ExtensionError,
    ExtensionManifest, ExtensionRegistrar, ExtensionStage, ExtensionState, Frontend, FrontendApi,
    FrontendError, FrontendManifest, HarnessExtension, PromptSectionProvider, ReloadReport,
};
pub use hooks::{
    AfterToolCallContext, AfterToolCallHook, AfterToolCallResult, AgentHooks,
    BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, FinishTurnHook,
    PrepareNextTurnHook, PrepareRequestHook, RequestAdjustment, TurnContext, TurnDecision,
};
pub use ids::{ProviderId, RunId};
pub use marketplace::{
    InstallReport, InstallScope, MarketplaceError, MarketplaceSkill, RemoveReport, ResolvedSkill,
    SharedMarketplace, SkillMarketplace,
};
pub use message::{
    AssistantMessage, Message, StopReason, SystemMessage, ToolResultMessage, UserMessage,
};
pub use model::{ApiFormat, Modality, ModelId, ModelInfo};
pub use provider::{
    CompletionRequest, CreditsCapability, Provider, ProviderError, ProviderEvent, ProviderMetadata,
    ProviderStream,
};
pub use skills::{
    DEFAULT_MAX_INSTRUCTIONS, InlineSkill, MAX_SKILL_NAME, SKILL_COMMAND_PREFIX, SKILL_FILE,
    SkillActivation, SkillActivationState, SkillArguments, SkillCommand, SkillDescriptor,
    SkillError, SkillEvent, SkillEventKind, SkillMetadata, SkillName, SkillProvider, SkillResource,
    SkillResources, SkillRoot, SkillSource, SkillState, parse_skill_command,
};
pub use thinking::ThinkingLevel;
pub use tools::{
    QueueMode, Tool, ToolCallContext, ToolDeclaration, ToolDescriptor, ToolExecutionMode,
    ToolResult, ToolUpdateSink,
};
pub use usage::{AccountCredits, ContextUsage, Cost, CostClass, ModelPricing, Usage, UsageTotals};

/// Wall-clock timestamp in milliseconds since the Unix epoch.
pub type Timestamp = i64;

/// The current time as a [`Timestamp`].
#[must_use]
pub fn now_millis() -> Timestamp {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
