//! The generic provider: one engine-owned implementation of [`Provider`] driven
//! entirely by a declarative [`ProviderProfile`].
//!
//! It owns the common execution pipeline — HTTP client, credential injection,
//! request encoding, SSE setup, protocol decoding, error classification, usage
//! (inside the decoders), cancellation, cost checks and the snapshot used for
//! synchronous model selection. A provider extension that serves one of the
//! three supported protocols supplies a profile and nothing else; a provider
//! with a genuinely different wire implements [`Provider`] directly.

use std::collections::HashSet;
use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::api::{
    AccountCredits, ApiFormat, AssistantMessage, AuthMethod, CompletionRequest, Credential,
    CreditsCapability, ModelId, ModelInfo, ModelSelection, Provider, ProviderError,
    ProviderMetadata, ProviderStream, Timestamp,
};
use crate::providers::generic::auth::api_key_method;
use crate::providers::generic::catalog::{CatalogSnapshot, attach_auth, fetch_catalog, snapshot};
use crate::providers::generic::profile::{AuthScheme, ProviderProfile};
use crate::providers::protocols::{chat, messages, responses};
use crate::providers::transport::error::{classify, parse_error_body};
use crate::providers::transport::open_sse_with;

/// Seconds allowed to establish the HTTP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// An engine-owned provider driven by a [`ProviderProfile`].
pub struct GenericProvider {
    profile: ProviderProfile,
    client: reqwest::Client,
    credential: RwLock<Option<String>>,
    snapshot: RwLock<CatalogSnapshot>,
    last_error: RwLock<Option<String>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for GenericProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GenericProvider")
            .field("id", &self.profile.metadata.id)
            .field("models", &self.models_len())
            .field("signed_in", &self.is_signed_in())
            .finish_non_exhaustive()
    }
}

impl GenericProvider {
    /// Builds a provider from its profile, resolving the initial credential from
    /// the profile's explicit secret and environment variables.
    #[must_use]
    pub fn new(profile: ProviderProfile) -> Self {
        let secret = profile.auth.resolve_secret();
        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .unwrap_or_default();
        Self {
            profile,
            client,
            credential: RwLock::new(secret),
            snapshot: RwLock::new(CatalogSnapshot::default()),
            last_error: RwLock::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// A provider that starts with no catalog and reports `reason`.
    ///
    /// It stays registered so the interface can show the failure and offer
    /// `/login`, instead of leaving the user with no provider to reach.
    #[must_use]
    pub fn unavailable(profile: ProviderProfile, reason: impl Into<String>) -> Self {
        let provider = Self::new(profile);
        *provider.write_error() = Some(reason.into());
        provider
    }

    /// The profile this provider was built from.
    #[must_use]
    pub fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    /// The models of the last successful fetch.
    #[must_use]
    pub fn catalog(&self) -> Vec<ModelInfo> {
        self.read_snapshot().models.clone()
    }

    /// When the catalog was last fetched successfully.
    #[must_use]
    pub fn fetched_at(&self) -> Option<Timestamp> {
        self.read_snapshot().fetched_at
    }

    /// The model the selection policy currently chooses.
    #[must_use]
    pub fn selected_model(&self) -> Option<ModelId> {
        let snapshot = self.read_snapshot();
        self.profile
            .selection
            .select(&snapshot.models)
            .map(|model| model.id.clone())
    }

    /// True when a credential is in force.
    #[must_use]
    pub fn is_signed_in(&self) -> bool {
        self.read_credential().is_some()
    }

    /// Fetches the catalog once and validates the pinned model.
    ///
    /// Startup uses this so a configured-but-unusable key or an unknown pinned
    /// model fails where the user can see it. A keyless provider still loads the
    /// public catalog; only the request needs a credential.
    ///
    /// # Errors
    ///
    /// Returns the catalog fetch failure or the selection-policy failure.
    pub async fn preload(&self) -> Result<(), ProviderError> {
        let models = self.fetch(CancellationToken::new()).await?;
        self.profile
            .selection
            .validate(&models, &self.profile.metadata.display_name)
    }

    /// The last catalog failure, when one is worth reporting.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.read_error().clone()
    }

    fn models_len(&self) -> usize {
        self.read_snapshot().models.len()
    }

    fn read_snapshot(&self) -> std::sync::RwLockReadGuard<'_, CatalogSnapshot> {
        self.snapshot
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_snapshot(&self) -> std::sync::RwLockWriteGuard<'_, CatalogSnapshot> {
        self.snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read_credential(&self) -> std::sync::RwLockReadGuard<'_, Option<String>> {
        self.credential
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_credential(&self) -> std::sync::RwLockWriteGuard<'_, Option<String>> {
        self.credential
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read_error(&self) -> std::sync::RwLockReadGuard<'_, Option<String>> {
        self.last_error
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_error(&self) -> std::sync::RwLockWriteGuard<'_, Option<String>> {
        self.last_error
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn credential(&self) -> Option<String> {
        self.read_credential().clone()
    }

    async fn fetch(&self, cancel: CancellationToken) -> Result<Vec<ModelInfo>, ProviderError> {
        let _guard = self.refresh_lock.lock().await;
        let secret = self.credential();
        let result = fetch_catalog(
            &self.client,
            &self.profile.catalog,
            &self.profile,
            secret.as_deref(),
            &cancel,
        )
        .await;
        match result {
            Ok(models) => {
                let models = deduplicate(models);
                *self.write_snapshot() = snapshot(models.clone());
                *self.write_error() = None;
                Ok(models)
            }
            Err(error) => {
                *self.write_error() = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Resolves the request's model against the catalog, if one was loaded.
    ///
    /// The catalog is authoritative for compatibility and cost: a caller-built
    /// [`ModelInfo`] may be stale or optimistic. With no catalog yet (a provider
    /// used directly without a preload), the request's own metadata is trusted.
    fn resolve_model(
        &self,
        request: &CompletionRequest,
        requested: &ApiFormat,
    ) -> Result<ModelInfo, ProviderError> {
        let snapshot = self.read_snapshot();
        if let Some(known) = snapshot
            .models
            .iter()
            .find(|model| model.id == request.model.id)
        {
            if !known.supports_protocol(requested) {
                let served = known
                    .supported_protocols
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ProviderError::UnsupportedModel {
                    model: request.model.id.model.clone(),
                    message: format!(
                        "the catalog does not serve `{}` on `{requested}` (advertised: {served})",
                        request.model.id.model
                    ),
                });
            }
            return Ok(known.clone());
        }
        if snapshot.is_loaded() {
            return Err(ProviderError::UnsupportedModel {
                model: request.model.id.model.clone(),
                message: format!(
                    "model is not in the current {} catalog",
                    self.profile.metadata.display_name
                ),
            });
        }
        Ok(request.model.clone())
    }

    fn encode(
        protocol: &ApiFormat,
        request: &CompletionRequest,
    ) -> Result<serde_json::Value, ProviderError> {
        match protocol {
            ApiFormat::OpenAiChatCompletions => Ok(chat::body(request, true)),
            ApiFormat::OpenAiResponses => Ok(responses::body(request, true)),
            ApiFormat::AnthropicMessages => Ok(messages::body(request, true)),
            other => Err(ProviderError::Other(format!(
                "unsupported api format `{other}`"
            ))),
        }
    }

    fn decode(
        protocol: &ApiFormat,
        events: crate::providers::transport::SseStream,
        message: AssistantMessage,
    ) -> Result<ProviderStream, ProviderError> {
        Ok(match protocol {
            ApiFormat::OpenAiChatCompletions => chat::stream(events, message),
            ApiFormat::OpenAiResponses => responses::stream(events, message),
            ApiFormat::AnthropicMessages => messages::stream(events, message),
            other => {
                return Err(ProviderError::Other(format!(
                    "unsupported api format `{other}`"
                )));
            }
        })
    }
}

#[async_trait]
impl Provider for GenericProvider {
    fn metadata(&self) -> ProviderMetadata {
        self.profile.metadata.clone()
    }

    async fn discover_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        if self.read_snapshot().is_loaded() {
            return Ok(self.catalog());
        }
        self.fetch(cancel).await
    }

    async fn refresh_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.fetch(cancel).await
    }

    fn default_model(&self) -> Option<ModelId> {
        self.selected_model()
    }

    fn selection_policy(&self) -> Option<ModelSelection> {
        self.profile
            .selection
            .require_verified_free
            .then_some(ModelSelection {
                require_verified_free: self.profile.selection.require_verified_free,
                allow_paid: self.profile.selection.allow_paid,
            })
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        let mut methods = self.profile.auth.methods.clone();
        if let Some(pasted) = &self.profile.auth.pasted_key {
            methods.push(api_key_method(&self.profile.metadata.id, pasted));
        }
        methods
    }

    fn set_credential(&self, credential: Credential) {
        let secret = credential.secret.trim();
        if secret.is_empty() {
            return;
        }
        *self.write_credential() = Some(secret.to_string());
    }

    fn readiness(&self) -> Option<String> {
        if self.profile.auth.scheme == AuthScheme::None {
            return None;
        }
        if !self.is_signed_in() {
            return Some(self.profile.not_signed_in_message());
        }
        self.last_error()
            .map(|error| format!("the last catalog refresh failed: {error}"))
    }

    async fn stream(
        &self,
        mut request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let requested = request.model.api_format.clone();
        let model = self.resolve_model(&request, &requested)?;
        let route = self.profile.route_for(&requested).cloned().ok_or_else(|| {
            ProviderError::Other(format!("the provider has no endpoint for `{requested}`"))
        })?;
        self.profile.cost.check(&model)?;

        request.model = model.clone();
        let body = Self::encode(&requested, &request)?;
        let bytes = serde_json::to_vec(&body).map_err(|error| {
            ProviderError::Other(format!("could not serialize request: {error}"))
        })?;
        if bytes.len() > self.profile.body_limit_bytes {
            return Err(ProviderError::RequestTooLarge {
                message: format!(
                    "the serialized request is {} bytes, over the {} byte limit; drop earlier images or compact the transcript",
                    bytes.len(),
                    self.profile.body_limit_bytes
                ),
            });
        }

        let client = self.client.clone();
        let scheme = self.profile.auth.scheme.clone();
        let secret = self.credential();
        let make = move || {
            let mut builder = client.post(&route.url).json(&body);
            builder = attach_auth(builder, &scheme, secret.as_deref());
            for (name, value) in &route.headers {
                builder = builder.header(name, value);
            }
            builder
        };
        let classifier = self.profile.classifier.clone();
        let events = open_sse_with(make, &cancel, move |status, text| {
            let parsed = parse_error_body(text);
            classifier
                .as_ref()
                .and_then(|rule| rule(status, &parsed))
                .unwrap_or_else(|| classify(status, &parsed))
        })
        .await?;

        let template = AssistantMessage::pending(
            requested.clone(),
            model.id.provider.clone(),
            model.id.model.clone(),
            request.thinking_level,
        );
        Self::decode(&requested, events, template)
    }

    async fn account_credits(&self, _cancel: CancellationToken) -> Option<AccountCredits> {
        None
    }

    fn credits_capability(&self) -> CreditsCapability {
        // No generic balance endpoint exists; a provider that has one implements
        // `Provider` directly.
        CreditsCapability::Unavailable
    }
}

/// Keeps the first of each model id.
fn deduplicate(models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter(|model| seen.insert(model.id.clone()))
        .collect()
}
