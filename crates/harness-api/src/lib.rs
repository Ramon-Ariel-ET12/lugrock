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

mod auth;
mod catalog;
mod commands;
mod compaction;
mod content;
mod error;
mod events;
mod extension;
pub mod frontmatter;
mod hooks;
mod ids;
mod interaction;
mod marketplace;
mod message;
mod model;
mod modes;
mod policy;
mod provider;
mod session;
mod skills;
mod stream;
mod thinking;
mod tools;
mod usage;

pub use auth::{
    AuthError, AuthFuture, AuthInteraction, AuthMethod, AuthMethodKind, Credential,
    CredentialStore, LoginReport, supported_interaction_kinds,
};
pub use catalog::{
    CatalogRefreshReport, CatalogStatus, ModelCatalog, ModelCatalogQuery, ProviderCatalog,
    ProviderRefresh,
};
pub use commands::{
    Command, CommandArgs, CommandContext, CommandDescriptor, CommandOutcome,
    index as index_commands,
};
pub use compaction::{
    CompactionCheckpoint, CompactionConfig, CompactionError, CompactionOutcome, CompactionReason,
    CompactionState, ContextBudget, MESSAGE_OVERHEAD_TOKENS, SUMMARY_CLOSE, SUMMARY_OPEN,
    estimate_tokens, input_limit, is_context_overflow, is_context_overflow_text, message_tokens,
};
pub use content::{BlockKind, Content, ImageContent, TextContent, ThinkingContent, ToolCall};
pub use error::HarnessError;
pub use events::{
    AgentEvent, AgentSnapshot, AgentStatus, EventEnvelope, ExtensionEvent, ExtensionEventKind,
    HarnessEvent, PendingToolCall, QueueSnapshot, RunEndReason, Subscription,
};
pub use extension::{
    Capability, CapabilityKind, CommandApi, ExtensionConfig, ExtensionContext, ExtensionError,
    ExtensionManifest, ExtensionRegistrar, ExtensionStage, ExtensionState, Frontend, FrontendApi,
    FrontendError, FrontendManifest, HarnessExtension, PromptSectionProvider, ReloadReport,
};
pub use frontmatter::{Frontmatter, FrontmatterError};
pub use hooks::{
    AfterToolCallContext, AfterToolCallHook, AfterToolCallResult, AgentHooks,
    BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, FinishTurnHook,
    PrepareNextTurnHook, PrepareRequestHook, RequestAdjustment, TurnContext, TurnDecision,
};
pub use ids::{ProviderId, RunId};
pub use interaction::{
    CancellationReason, ConfirmSpec, FieldId, FormField, FormFieldKind, FormSpec,
    InteractionAnswer, InteractionBody, InteractionError, InteractionEvent, InteractionEventKind,
    InteractionHost, InteractionId, InteractionKind, InteractionOption, InteractionOrigin,
    InteractionOutcome, InteractionRequest, InteractionResponse, InteractionSeverity, NotesSpec,
    OptionId, PendingInteraction, SelectFilter, SelectSection, SelectSpec, TextSpec,
};
pub use marketplace::{
    InstallReport, InstallScope, MarketplaceError, MarketplaceSkill, RemoveReport, ResolvedSkill,
    SharedMarketplace, SkillMarketplace,
};
pub use message::{
    AssistantMessage, Message, StopReason, SystemMessage, ToolResultMessage, UserMessage,
    merged_sections,
};
pub use model::{
    ApiFormat, Modality, ModelCapabilities, ModelCapability, ModelId, ModelInfo, Support,
};
pub use modes::{ModeInfo, ModeSwitcher};
pub use policy::{
    ALLOW_ONCE, ALLOW_SESSION, ExecutionContext, PolicyAsk, PolicyDecision, PolicyDeny, REJECT,
    SandboxSpec, ToolPolicy, ToolRequest,
};
pub use provider::{
    CompletionRequest, CreditsCapability, Provider, ProviderError, ProviderEvent, ProviderMetadata,
    ProviderStream,
};
pub use session::{
    ActiveSession, MAX_TITLE_CHARS, SESSION_META_VERSION, SessionMeta, SessionSummary, clamp_title,
    title_of,
};
pub use skills::{
    DEFAULT_MAX_INSTRUCTIONS, InlineSkill, MAX_SKILL_NAME, SKILL_COMMAND_PREFIX, SKILL_FILE,
    SkillActivation, SkillActivationState, SkillArguments, SkillCommand, SkillDescriptor,
    SkillError, SkillEvent, SkillEventKind, SkillMetadata, SkillName, SkillProvider, SkillResource,
    SkillResources, SkillRoot, SkillSource, SkillState, parse_skill_command,
};
pub use stream::{NOT_TERMINATED, PartialResponse, parse_tool_arguments};
pub use thinking::ThinkingLevel;
pub use tools::{
    QueueMode, Tool, ToolCallContext, ToolDeclaration, ToolDescriptor, ToolExecutionMode,
    ToolResult, ToolUpdateSink,
};
pub use usage::{
    AccountCredits, ContextUsage, Cost, CostClass, ModelPricing, PricingUnit, Usage, UsageTotals,
};

/// The contract version an extension package declares in its manifest.
///
/// One number, bumped only for an incompatible change to [`HarnessExtension`],
/// [`Provider`] or [`Frontend`]. Additive operations within a version are not a
/// bump, so an old package keeps working against a newer runtime.
pub const API_VERSION: &str = "1";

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
