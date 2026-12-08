//! The engine's own contract: state, events, messages, the provider and
//! extension traits, and the frontend-facing command surface.
//!
//! These types are the vocabulary the runtime and every capability share. They
//! perform no I/O and start no runtime, so an extension can hold them without
//! pulling in an HTTP client or an interface. The `harness-sdk` crate re-exports
//! them, which is the surface an extension author actually uses.
//!
//! The contract lives inside the engine so the provider transport, the protocol
//! adapters and the extension host share one set of types; the SDK is a curated
//! facade over it, not a second copy.

pub mod auth;
pub mod catalog;
pub mod commands;
pub mod compaction;
pub mod content;
pub mod error;
pub mod events;
pub mod extension;
pub mod frontmatter;
pub mod ids;
pub mod interaction;
pub mod marketplace;
pub mod message;
pub mod model;
pub mod modes;
pub mod policy;
pub mod provider;
pub mod session;
pub mod settings;
pub mod skills;
pub mod stream;
pub mod thinking;
pub mod tools;
pub mod usage;

pub use self::auth::{
    AuthError, AuthFuture, AuthInteraction, AuthMethod, AuthMethodKind, Credential,
    CredentialStore, LoginReport, supported_interaction_kinds,
};
pub use self::catalog::{
    CatalogRefreshReport, CatalogStatus, ModelCatalog, ModelCatalogQuery, ProviderCatalog,
    ProviderRefresh,
};
pub use self::commands::{
    Command, CommandArgs, CommandContext, CommandDescriptor, CommandOutcome,
    index as index_commands,
};
pub use self::compaction::{
    CompactionCheckpoint, CompactionConfig, CompactionError, CompactionOutcome, CompactionReason,
    CompactionState, ContextBudget, MESSAGE_OVERHEAD_TOKENS, SUMMARY_CLOSE, SUMMARY_OPEN,
    estimate_tokens, input_limit, is_context_overflow, is_context_overflow_text, message_tokens,
};
pub use self::content::{BlockKind, Content, ImageContent, TextContent, ThinkingContent, ToolCall};
pub use self::error::HarnessError;
pub use self::events::{
    AgentEvent, AgentSnapshot, AgentStatus, EventEnvelope, ExtensionEvent, ExtensionEventKind,
    HarnessEvent, PendingToolCall, QueueSnapshot, RunEndReason, Subscription,
};
pub use self::extension::{
    Capability, CapabilityKind, CommandApi, ExtensionConfig, ExtensionContext, ExtensionError,
    ExtensionManifest, ExtensionRegistrar, ExtensionStage, ExtensionState, Frontend, FrontendApi,
    FrontendError, FrontendManifest, HarnessExtension, PromptSectionProvider, ReloadReport,
};
pub use self::frontmatter::{Frontmatter, FrontmatterError};
pub use self::ids::{ProviderId, RunId};
pub use self::interaction::{
    CancellationReason, ConfirmSpec, FieldId, FormField, FormFieldKind, FormSpec,
    InteractionAnswer, InteractionBody, InteractionError, InteractionEvent, InteractionEventKind,
    InteractionHost, InteractionId, InteractionKind, InteractionOption, InteractionOrigin,
    InteractionOutcome, InteractionRequest, InteractionResponse, InteractionSeverity, NotesSpec,
    OptionId, PendingInteraction, SelectFilter, SelectSection, SelectSpec, TextSpec,
};
pub use self::marketplace::{
    InstallReport, InstallScope, MarketplaceError, MarketplaceSkill, RemoveReport, ResolvedSkill,
    SharedMarketplace, SkillMarketplace,
};
pub use self::message::{
    AssistantMessage, Message, StopReason, SystemMessage, ToolResultMessage, UserMessage,
    merged_sections,
};
pub use self::model::{
    ApiFormat, Modality, ModelCapabilities, ModelCapability, ModelId, ModelInfo, Support,
};
pub use self::modes::{ModeInfo, ModeSwitcher};
pub use self::policy::{
    ALLOW_ONCE, ALLOW_SESSION, ExecutionContext, PolicyAsk, PolicyDecision, PolicyDeny, REJECT,
    SandboxSpec, ToolPolicy, ToolRequest,
};
pub use self::provider::{
    CompletionRequest, CreditsCapability, ModelSelection, Provider, ProviderError, ProviderEvent,
    ProviderMetadata, ProviderStream,
};
pub use self::session::{
    ActiveSession, MAX_TITLE_CHARS, SESSION_META_VERSION, SessionMeta, SessionSummary, clamp_title,
    title_of,
};
pub use self::settings::{SETTING_KEYS, SettingEntry, SettingError, SettingKind, Settings};
pub use self::skills::{
    DEFAULT_MAX_INSTRUCTIONS, InlineSkill, MAX_SKILL_NAME, SKILL_COMMAND_PREFIX, SKILL_FILE,
    SkillActivation, SkillActivationState, SkillArguments, SkillCommand, SkillDescriptor,
    SkillError, SkillEvent, SkillEventKind, SkillMetadata, SkillName, SkillProvider, SkillResource,
    SkillResources, SkillRoot, SkillSource, SkillState, parse_skill_command,
};
pub use self::stream::{NOT_TERMINATED, PartialResponse, parse_tool_arguments};
pub use self::thinking::ThinkingLevel;
pub use self::tools::{
    QueueMode, Tool, ToolCallContext, ToolDeclaration, ToolDescriptor, ToolExecutionMode,
    ToolResult, ToolUpdateSink,
};
pub use self::usage::{
    AccountCredits, ContextUsage, Cost, CostClass, ModelPricing, PricingUnit, Usage, UsageTotals,
};
pub use crate::hooks::{
    AfterToolCallContext, AfterToolCallHook, AfterToolCallResult, AgentHooks,
    BeforeToolCallContext, BeforeToolCallHook, BeforeToolCallResult, FinishTurnHook,
    PrepareNextTurnHook, PrepareRequestHook, RequestAdjustment, TurnContext, TurnDecision,
};

/// The contract version an extension package declares in its manifest.
///
/// One number, bumped only for an incompatible change to
/// [`HarnessExtension`], [`Provider`] or [`Frontend`]. Additive operations
/// within a version are not a bump, so an old package keeps working against a
/// newer runtime.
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
