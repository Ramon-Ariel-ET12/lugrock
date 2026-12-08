//! Provider infrastructure: the reusable pieces every provider extension builds
//! on, plus the runtime's registry.
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`transport`] | HTTP and SSE: retry, backoff, `Retry-After`, cancellation, error classification, usage JSON helpers |
//! | [`protocols`] | the three reusable wire adapters (Chat Completions, Responses, Messages), the usage shapes and the shared stream driver |
//! | [`registry`] | the runtime's provider registry and aggregated model catalog |
//! | [`catalog`] | the catalog cache and refresh policy shared by registry and providers |
//! | [`auth`] | credential routing and the interaction surface a login flow receives |
//!
//! A provider extension keeps its vendor facts (endpoints, auth headers, catalog
//! parsing, route choice, cost policy, quirks) and reuses everything above. The
//! runtime reaches a provider through [`crate::api::Provider`] and nothing else.

pub mod auth;
pub mod catalog;
pub mod protocols;
pub mod registry;
pub mod transport;

pub use self::catalog::ProviderCache;
pub use self::protocols::{chat, messages, responses, wire};
pub use self::registry::ProviderRegistry;
pub use self::transport::{
    SseEvent, SseStream, advertised_reasoning_effort, classify, classify_with, field_bool,
    field_object, field_str, field_u64, from_response, open_sse, open_sse_with, parse_error_body,
    retry_delay, retryable_status,
};
