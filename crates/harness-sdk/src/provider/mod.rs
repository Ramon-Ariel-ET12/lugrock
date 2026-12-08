//! Building a model provider.
//!
//! A standard provider declares a [`generic::ProviderProfile`]: identity,
//! endpoints, authentication, a catalog parser and its cost/selection policies.
//! The engine then runs HTTP, SSE, retry, cancellation, credential injection,
//! protocol encoding/decoding, error classification and the request-time cost
//! check. A provider with a genuinely different wire implements [`Provider`]
//! directly.
//!
//! ```text
//! let profile = ProviderProfile::new(metadata, CatalogSpec::new(url, parser))
//!     .with_route(RouteDefinition::new(ApiFormat::OpenAiChatCompletions, url))
//!     .with_auth(AuthSpec::bearer(["VENDOR_API_KEY"]));
//! let provider = GenericProvider::new(profile);
//! ```
//!
//! The lower-level adapters remain available for a custom provider:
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

/// The engine-owned execution pipeline driven by a declarative profile.
pub use harness_core::providers::generic;

/// The reusable wire protocol adapters.
pub use harness_core::providers::protocols;

/// The reusable transport: SSE, retry, error classification, JSON helpers.
pub use harness_core::providers::transport;

/// The stream driver a new protocol decoder plugs into.
pub use harness_core::providers::protocols::wire::{Format, Pump, drive};
