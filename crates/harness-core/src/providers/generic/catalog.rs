//! The catalog half of the generic provider: where the list is fetched and how
//! a provider's own response shape is normalized.
//!
//! The engine owns the request lifecycle — cancellation, status handling, error
//! classification — and the runtime owns the cache and freshness. An extension
//! supplies the URL, whether the request is authenticated, extra headers and a
//! parser that turns its response into the canonical [`ModelInfo`] list.

use std::sync::Arc;

use reqwest::RequestBuilder;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::api::{ModelInfo, ProviderError, Timestamp, now_millis};
use crate::providers::generic::profile::{AuthScheme, ProviderProfile};

/// Turns one provider catalog response into canonical models.
///
/// A provider whose response is already a standard model list only needs to map
/// its fields; one with a proprietary envelope parses it here. Returning
/// [`ProviderError::Protocol`] for an unreadable body keeps the failure typed.
pub trait CatalogParser: Send + Sync {
    /// Parses one catalog body.
    ///
    /// # Errors
    ///
    /// Returns a protocol error when the body does not match the provider's
    /// documented shape, or when it contains no routable model.
    fn parse(&self, body: &str) -> Result<Vec<ModelInfo>, ProviderError>;
}

/// Where a provider's catalog lives and how to read it.
pub struct CatalogSpec {
    /// Absolute URL of the catalog endpoint.
    pub url: String,
    /// Whether the request carries the provider credential.
    pub requires_auth: bool,
    /// Extra headers the endpoint needs.
    pub headers: Vec<(String, String)>,
    /// The provider-specific normalizer.
    pub parser: Arc<dyn CatalogParser>,
}

impl CatalogSpec {
    /// A public catalog read by `parser`.
    #[must_use]
    pub fn new(url: impl Into<String>, parser: Arc<dyn CatalogParser>) -> Self {
        Self {
            url: url.into(),
            requires_auth: false,
            headers: Vec::new(),
            parser,
        }
    }

    /// Authenticates the catalog request too.
    #[must_use]
    pub fn authenticated(mut self) -> Self {
        self.requires_auth = true;
        self
    }

    /// Adds one header.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// The last successful catalog, kept for synchronous model selection.
///
/// It is not a second lifecycle: the runtime's `ProviderCache` owns freshness,
/// errors and refresh policy. This is the snapshot a synchronous
/// `default_model()` and a diagnostics view read.
#[derive(Debug, Default)]
pub struct CatalogSnapshot {
    /// Models of the last successful fetch.
    pub models: Vec<ModelInfo>,
    /// When that fetch succeeded.
    pub fetched_at: Option<Timestamp>,
}

impl CatalogSnapshot {
    /// True once a fetch has succeeded, even if it returned no model.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.fetched_at.is_some()
    }
}

/// Attaches the provider's credential to a request.
pub(crate) fn attach_auth(
    builder: RequestBuilder,
    scheme: &AuthScheme,
    secret: Option<&str>,
) -> RequestBuilder {
    match (scheme, secret) {
        (AuthScheme::Bearer, Some(secret)) => builder.bearer_auth(secret),
        (AuthScheme::Header(name), Some(secret)) => builder.header(name, secret),
        _ => builder,
    }
}

/// Fetches and parses one catalog body.
///
/// Cancellation during connect and while the body arrives returns
/// [`ProviderError::Cancelled`]; a non-2xx answer is classified with the
/// provider's rule before the shared table.
///
/// # Errors
///
/// Returns the transport, cancellation, classification or parser failure.
pub async fn fetch_catalog(
    client: &reqwest::Client,
    spec: &CatalogSpec,
    profile: &ProviderProfile,
    secret: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Vec<ModelInfo>, ProviderError> {
    let mut request = client.get(&spec.url);
    if spec.requires_auth {
        request = attach_auth(request, &profile.auth.scheme, secret);
    }
    for (name, value) in &spec.headers {
        request = request.header(name, value);
    }

    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ProviderError::Cancelled),
        response = request.send() => {
            response.map_err(|error| ProviderError::Transport(error.to_string()))?
        }
    };
    let status = response.status();
    let body = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ProviderError::Cancelled),
        body = response.text() => body.unwrap_or_default(),
    };
    if !status.is_success() {
        return Err(profile.classify(status.as_u16(), &body));
    }
    spec.parser.parse(&body)
}

/// A catalog response with an optional `data` envelope.
///
/// Many model endpoints answer either `{"data": [...]}` or a bare array; this
/// keeps the provider's parser tolerant without the engine guessing.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum CatalogEnvelope<T> {
    /// An object with a `data` list.
    Enveloped(DataEnvelope<T>),
    /// A bare list.
    Bare(Vec<T>),
}

/// The `{"data": [...]}` half of [`CatalogEnvelope`].
#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
pub struct DataEnvelope<T> {
    /// The models.
    #[serde(default)]
    pub data: Vec<T>,
}

impl<T> CatalogEnvelope<T> {
    /// The models, whichever shape the provider used.
    #[must_use]
    pub fn into_models(self) -> Vec<T> {
        match self {
            Self::Enveloped(envelope) => envelope.data,
            Self::Bare(models) => models,
        }
    }
}

/// A snapshot stamped with the moment it was fetched.
#[must_use]
pub fn snapshot(models: Vec<ModelInfo>) -> CatalogSnapshot {
    CatalogSnapshot {
        models,
        fetched_at: Some(now_millis()),
    }
}
