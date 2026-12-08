//! Generic provider execution: the engine runs a provider from a profile.
//!
//! An extension that connects a standard provider declares identity, endpoints,
//! authentication, a catalog parser and its policies ([`profile`]). The engine
//! then owns HTTP, SSE, retry, cancellation, credential injection, protocol
//! encoding and decoding, error classification and the request-time cost check
//! ([`provider::GenericProvider`]). The extension keeps only vendor facts.
//!
//! A provider with a genuinely different wire format implements
//! [`crate::api::Provider`] directly; that is the explicit escape hatch, not the
//! expected path.

pub mod auth;
pub mod catalog;
pub mod profile;
pub mod provider;

pub use self::auth::api_key_method;
pub use self::catalog::{
    CatalogEnvelope, CatalogParser, CatalogSnapshot, CatalogSpec, DataEnvelope, fetch_catalog,
    snapshot,
};
pub use self::profile::{
    AuthScheme, AuthSpec, ClassifyFn, CostPolicy, PastedKey, ProviderProfile, RouteDefinition,
    SelectionPolicy,
};
pub use self::provider::GenericProvider;
