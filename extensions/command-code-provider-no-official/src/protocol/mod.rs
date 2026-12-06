//! Protocol adapters: request encoding and SSE decoding per wire format.
//!
//! The transport half — decoding SSE, retry and backoff, error classification,
//! usage mapping, null-tolerant field reads — comes from `provider-protocols`.
//! What stays here is the vendor half: which paths this gateway serves, which
//! request shape each route takes, and the quirks its responses carry.

pub mod chat;
pub mod messages;
pub mod responses;

pub use provider_protocols::{
    SseEvent, SseStream, advertised_reasoning_effort, field_bool, field_object, field_str,
    field_u64, open_sse_with,
};
