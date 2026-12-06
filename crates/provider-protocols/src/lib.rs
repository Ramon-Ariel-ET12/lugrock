//! Protocol-level plumbing shared by every model provider.
//!
//! A provider extension is supposed to keep its vendor facts — credentials, base
//! URLs, catalog, route selection, cost policy, quirks — and reuse everything
//! that is the same whatever vendor it talks to. This crate is that "everything":
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`sse`] | server-sent events: decode, retry, backoff, `Retry-After`, cancellation |
//! | [`error`] | error-envelope parsing and HTTP status → [`harness_api::ProviderError`] |
//! | [`usage`] | the three wire usage shapes → [`harness_api::Usage`] |
//! | [`json`] | null-tolerant field readers for hand-parsed payloads |
//! | [`request`] | request parameters derived from model metadata |
//! | [`wire`] | the stream driver a protocol decoder plugs into |
//!
//! It depends on [`harness_api`] and on HTTP/serialization libraries, never on
//! `harness-core`, on an extension, or on a user interface: the runtime stays
//! free of HTTP, and a provider that only needs the contract never pulls this
//! crate in.
//!
//! Block assembly lives in `harness_api` itself
//! ([`harness_api::PartialResponse`]) because it is a pure transformation over
//! contract types. Vendor policy never lives here: a price rule, a `:free`
//! suffix, a zero-data-retention header or a body limit belongs to the provider
//! that documents it.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod error;
pub mod json;
pub mod request;
pub mod sse;
pub mod usage;
pub mod wire;

pub use error::{
    ErrorBody, classify, classify_with, from_response, parse_error_body, retryable_status,
};
pub use json::{field_bool, field_object, field_str, field_u64};
pub use request::advertised_reasoning_effort;
pub use sse::{MAX_ATTEMPTS, SseEvent, SseStream, open_sse, open_sse_with, retry_delay};
pub use usage::{AnthropicUsage, ChatUsage, ResponsesUsage};
pub use wire::{Format, Pump, drive};
