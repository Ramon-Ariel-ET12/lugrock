//! The reusable protocol adapters: how one wire format's request is encoded and
//! its stream decoded.
//!
//! Each adapter is generic over the wire — `OpenAI` Chat Completions, `OpenAI`
//! Responses, Anthropic Messages — and knows nothing about a particular vendor.
//! A provider that serves one of these protocols reuses the adapter and supplies
//! only its vendor facts (endpoints, auth, catalog, quirks); it does not write a
//! second copy of the encoder or the decoder.
//!
//! `usage` and `wire` are the shared plumbing both this module and the transport
//! rely on: the three wire usage shapes and the stream driver
//! ([`crate::providers::protocols::wire::drive`]) a decoder plugs into.
//!
//! Vendor divergences that a protocol really does carry stay in the adapter's
//! caller: which path a route uses, which extra header it needs, or a model-name
//! marker that selects one request shape. Nothing here names a vendor.

pub mod chat;
pub mod messages;
pub mod responses;
pub mod usage;
pub mod wire;

pub use self::usage::{AnthropicUsage, ChatUsage, ResponsesUsage};
pub use self::wire::{Format, Pump, drive};
