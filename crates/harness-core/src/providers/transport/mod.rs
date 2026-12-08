//! The transport half of the provider infrastructure: the part that is the same
//! whatever vendor or wire format a provider speaks.
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`sse`] | server-sent events: decode, retry, backoff, `Retry-After`, cancellation |
//! | [`error`] | error-envelope parsing and HTTP status → [`crate::api::ProviderError`] |
//! | [`json`] | null-tolerant field readers for hand-parsed payloads |
//! | [`request`] | request parameters derived from model metadata |
//!
//! It is owned by the engine because every provider needs it and none of it is
//! vendor-specific. Vendor policy never lives here: a price rule, a `:free`
//! suffix, a zero-data-retention header or a body limit belongs to the provider
//! that documents it.

pub mod error;
pub mod json;
pub mod request;
pub mod sse;

pub use self::error::{
    ErrorBody, classify, classify_with, from_response, parse_error_body, retryable_status,
};
pub use self::json::{field_bool, field_object, field_str, field_u64};
pub use self::request::advertised_reasoning_effort;
pub use self::sse::{MAX_ATTEMPTS, SseEvent, SseStream, open_sse, open_sse_with, retry_delay};
