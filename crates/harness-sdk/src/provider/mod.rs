//! Building a model provider.
//!
//! An extension implements [`Provider`] and registers it through
//! [`crate::context::ExtensionContext::register_provider`]. Everything generic —
//! HTTP, SSE, retry, error classification, usage mapping, the request encoders and
//! the stream decoders for the three supported wire formats — comes from here, so
//! a provider crate is vendor facts plus a profile, not a second protocol
//! implementation.
//!
//! ```text
//! harness_sdk::provider::protocols::chat::body(&request, true)   // encode
//! harness_sdk::provider::transport::open_sse_with(...)           // send + retry
//! harness_sdk::provider::protocols::chat::stream(events, msg)    // decode
//! ```

pub use harness_core::api::{
    AccountCredits, ApiFormat, AssistantMessage, AuthError, AuthInteraction, AuthMethod,
    AuthMethodKind, BlockKind, CompletionRequest, Content, Credential, CreditsCapability,
    LoginReport, Message, Modality, ModelCapabilities, ModelCapability, ModelCatalog, ModelId,
    ModelInfo, ModelPricing, Provider, ProviderCatalog, ProviderError, ProviderEvent, ProviderId,
    ProviderMetadata, ProviderStream, StopReason, Support, ThinkingContent, ThinkingLevel,
    ToolCall, Usage, UsageTotals,
};

/// The reusable wire protocol adapters.
pub use harness_core::providers::protocols;

/// The reusable transport: SSE, retry, error classification, JSON helpers.
pub use harness_core::providers::transport;

/// The stream driver a new protocol decoder plugs into.
pub use harness_core::providers::protocols::wire::{Format, Pump, drive};
