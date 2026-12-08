//! The provider implementation: catalog state, request dispatch, and
//! normalisation of the three wire formats into provider events.

use std::collections::BTreeMap;
use std::sync::RwLock;

use async_trait::async_trait;
use harness_sdk::{
    AccountCredits, AssistantMessage, AuthMethod, AuthMethodKind, CompletionRequest, CostClass,
    Credential, CreditsCapability, ExtensionError, HarnessError, InteractionRequest, ModelId,
    ModelInfo, Provider, ProviderError, ProviderMetadata, ProviderStream, TextSpec, Timestamp,
    now_millis,
};
use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::catalog::{
    CatalogModel, ParsedCatalog, RawCatalog, Route, index, parse_catalog, provider_metadata,
    verified_free,
};
use crate::config::{ANTHROPIC_VERSION, Config, ZDR_REFUSAL_CODE};
use harness_sdk::provider::protocols::{chat, messages, responses};
use harness_sdk::provider::transport::{classify_with, open_sse_with};

/// Extension version reported by provider metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Seconds allowed for the catalog request.
const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Cached catalog state, replaced atomically after a successful refresh.
#[derive(Debug, Default)]
struct CatalogState {
    /// One entry per model, with its route. This is the single cached copy: the
    /// registry in the engine owns the presentation catalog.
    index: BTreeMap<String, CatalogModel>,
    fetched_at: Option<Timestamp>,
    loaded: bool,
    /// Why the last refresh failed, cleared by a successful one.
    error: Option<String>,
}

/// A Command Code provider with a catalog loaded at startup and refreshable.
///
/// The key is behind a lock, not in [`Config`]: `/login` replaces it while the
/// provider is registered, and the next request and the next catalog refresh use
/// the new one without a rebuild.
pub struct CommandCodeProvider {
    config: Config,
    key: RwLock<Option<String>>,
    client: Client,
    catalog_client: Client,
    state: RwLock<CatalogState>,
    refresh_lock: tokio::sync::Mutex<()>,
    default_model: Option<ModelId>,
}

impl std::fmt::Debug for CommandCodeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandCodeProvider")
            .field(
                "models",
                &self.cached_models().map_or(0, |models| models.len()),
            )
            .field("default_model", &self.default_model)
            .finish_non_exhaustive()
    }
}

impl CommandCodeProvider {
    /// Wraps a prepared catalog.
    #[must_use]
    pub fn new(config: Config, catalog: &[CatalogModel], default_model: Option<ModelId>) -> Self {
        let state = state_from(catalog);
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let key = config.key().map(str::to_string);
        Self {
            config,
            key: RwLock::new(key),
            client,
            catalog_client: Client::new(),
            state: RwLock::new(state),
            refresh_lock: tokio::sync::Mutex::new(()),
            default_model,
        }
    }

    fn with_state(
        config: Config,
        client: Client,
        catalog_client: Client,
        state: CatalogState,
        default_model: Option<ModelId>,
    ) -> Self {
        let key = config.key().map(str::to_string);
        Self {
            config,
            key: RwLock::new(key),
            client,
            catalog_client,
            state: RwLock::new(state),
            refresh_lock: tokio::sync::Mutex::new(()),
            default_model,
        }
    }

    /// A provider that starts without a catalog, with the reason it has none.
    ///
    /// It is still registered, so the interface can name it, say what is wrong
    /// and offer `/login`; failing initialization instead would leave nothing to
    /// sign in to.
    #[must_use]
    pub fn unavailable(config: Config, reason: impl Into<String>) -> Self {
        let provider = Self::new(config, &[], None);
        provider.write_state().error = Some(reason.into());
        provider
    }

    /// The bearer token, when the provider has one.
    #[must_use]
    pub fn key(&self) -> Option<String> {
        self.read_key().clone()
    }

    /// Where the key came from, for a log line. Never the key itself.
    #[must_use]
    pub fn credential_source(&self) -> &'static str {
        if self.key().is_some() {
            "a credential"
        } else {
            "none; run /login"
        }
    }

    /// True when a credential is in use.
    #[must_use]
    pub fn is_signed_in(&self) -> bool {
        self.read_key().is_some()
    }

    fn read_key(&self) -> std::sync::RwLockReadGuard<'_, Option<String>> {
        self.key
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_key(&self) -> std::sync::RwLockWriteGuard<'_, Option<String>> {
        self.key
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_state(&self) -> std::sync::RwLockWriteGuard<'_, CatalogState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Fetches the catalog with an explicit key, for verifying a login before it
    /// is stored.
    async fn verify_with(&self, key: &str, cancel: CancellationToken) -> Result<(), ProviderError> {
        let mut config = self.config.clone();
        config.api_key = Some(key.to_string());
        fetch_catalog(&self.catalog_client, &config, &cancel).await?;
        Ok(())
    }

    /// Fetches the catalog and validates the configured model.
    ///
    /// Fails with an actionable error when the catalog is unreachable, when the
    /// requested model is unknown, or when it is not verifiably free and the
    /// caller did not opt in with `CMD_ALLOW_PAID=1`. A missing key is not a
    /// failure: the catalog is public, so the free models are known before
    /// signing in, and only a request needs the credential.
    pub async fn load(config: Config) -> Result<Self, ExtensionError> {
        let client = Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|error| ExtensionError::initialize(format!("http client: {error}")))?;
        let catalog_client = Client::builder()
            .timeout(CATALOG_TIMEOUT)
            .build()
            .map_err(|error| ExtensionError::initialize(format!("http client: {error}")))?;
        let cancel = CancellationToken::new();
        let raw = fetch_catalog(&catalog_client, &config, &cancel)
            .await
            .map_err(|error| ExtensionError::initialize(error.to_string()))?;
        let parsed = parse_catalog(&raw, &config.openai_base, &config.anthropic_base);
        log_parse(&parsed);
        if parsed.models.is_empty() {
            return Err(ExtensionError::initialize(
                "the Command Code catalog returned no model with a supported endpoint",
            ));
        }
        let default_model =
            select_model(&parsed.models, config.model.as_deref(), config.allow_paid)?;
        Ok(Self::with_state(
            config,
            client,
            catalog_client,
            state_from(&parsed.models),
            default_model,
        ))
    }

    /// Models of the current cached catalog.
    #[must_use]
    pub fn catalog(&self) -> Vec<ModelInfo> {
        self.cached_models().unwrap_or_default()
    }

    /// Catalog entries with their routes, for diagnostics.
    #[must_use]
    pub fn routes(&self) -> BTreeMap<String, Route> {
        self.read()
            .index
            .iter()
            .map(|(id, model)| (id.clone(), model.route))
            .collect()
    }

    /// When the catalog was last refreshed successfully.
    #[must_use]
    pub fn fetched_at(&self) -> Option<Timestamp> {
        self.read().fetched_at
    }

    /// The model selected for this provider.
    #[must_use]
    pub fn selected_model(&self) -> Option<&ModelId> {
        self.default_model.as_ref()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, CatalogState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, CatalogState> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cached_models(&self) -> Option<Vec<ModelInfo>> {
        let state = self.read();
        state.loaded.then(|| {
            state
                .index
                .values()
                .map(|model| model.info.clone())
                .collect()
        })
    }

    /// Fetches the live catalog and replaces the cached one only on success.
    ///
    /// The catalog is public, so this works before signing in: that is what lets
    /// a fresh install show the free models and pick one, with only the request
    /// itself waiting for `/login`.
    async fn refresh_catalog(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        let _guard = self.refresh_lock.lock().await;
        let config = self.config.clone();
        let result = fetch_catalog(&self.catalog_client, &config, &cancel).await;
        let raw = match result {
            Ok(raw) => raw,
            Err(error) => {
                self.write_state().error = Some(error.to_string());
                return Err(error);
            }
        };
        let parsed = parse_catalog(&raw, &config.openai_base, &config.anthropic_base);
        log_parse(&parsed);
        if parsed.models.is_empty() {
            let message =
                "the Command Code catalog returned no model with a supported endpoint".to_string();
            self.write_state().error = Some(message.clone());
            return Err(ProviderError::Protocol(message));
        }
        let mut state = self.write();
        state.index = index(&parsed.models);
        state.fetched_at = Some(now_millis());
        state.loaded = true;
        state.error = None;
        Ok(state
            .index
            .values()
            .map(|model| model.info.clone())
            .collect())
    }

    fn endpoint(&self, route: Route) -> String {
        let base = if route.uses_openai_base() {
            self.config.openai_base.clone()
        } else {
            self.config.anthropic_base.clone()
        };
        format!("{base}{}", route.path())
    }

    fn request(&self, route: Route, body: &Value) -> RequestBuilder {
        let mut builder = self.client.post(self.endpoint(route)).json(body);
        if let Some(key) = self.key() {
            builder = builder.bearer_auth(key);
        }
        if route == Route::Messages {
            builder = builder.header("anthropic-version", ANTHROPIC_VERSION);
        }
        if let Some((header, value)) = self.config.zdr_header() {
            builder = builder.header(header, value);
        }
        builder
    }

    fn check_cost_safety(&self, model: &ModelInfo) -> Result<(), ProviderError> {
        if model.cost_class == CostClass::VerifiedFree || self.config.allow_paid {
            return Ok(());
        }
        Err(ProviderError::Other(format!(
            "refusing to call `{}`: its price is {} and CMD_ALLOW_PAID is not set. \
             Set CMD_ALLOW_PAID=1 to allow this request, or select a verifiably free model.",
            model.id.model,
            match model.cost_class {
                CostClass::Priced => "published as paid",
                CostClass::Unknown => "unknown to the catalog",
                CostClass::VerifiedFree => "free",
            }
        )))
    }
}

fn state_from(catalog: &[CatalogModel]) -> CatalogState {
    CatalogState {
        index: index(catalog),
        fetched_at: Some(now_millis()),
        loaded: true,
        error: None,
    }
}

fn log_parse(parsed: &ParsedCatalog) {
    if !parsed.skipped.is_empty() {
        tracing::debug!(
            skipped = %parsed.skipped.join(", "),
            "models without a supported endpoint were ignored"
        );
    }
    if !parsed.duplicates.is_empty() {
        tracing::warn!(
            duplicates = %parsed.duplicates.join(", "),
            "the catalog repeated a model id; the first entry was kept"
        );
    }
}

#[async_trait]
impl Provider for CommandCodeProvider {
    fn metadata(&self) -> ProviderMetadata {
        provider_metadata(VERSION)
    }

    async fn discover_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        match self.cached_models() {
            Some(models) => Ok(models),
            None => self.refresh_catalog(cancel).await,
        }
    }

    async fn refresh_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.refresh_catalog(cancel).await
    }

    fn default_model(&self) -> Option<ModelId> {
        // Recomputed from the live catalog, not cached: a login replaces the
        // catalog, and a default that outlived its catalog would name a model the
        // new account cannot call.
        let catalog = self
            .read()
            .index
            .values()
            .cloned()
            .collect::<Vec<CatalogModel>>();
        if catalog.is_empty() {
            return self.default_model.clone();
        }
        select_model(
            &catalog,
            self.config.model.as_deref(),
            self.config.allow_paid,
        )
        .ok()
        .flatten()
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        // Browser first: it is the flow the vendor's own CLI runs, and it costs
        // the user no copy-paste. The pasted key stays for the case where the
        // browser cannot reach this machine.
        vec![oauth_method(), api_key_method()]
    }

    fn set_credential(&self, credential: Credential) {
        if credential.secret.trim().is_empty() {
            return;
        }
        *self.write_key() = Some(credential.secret);
        // The catalog is public, so a new credential does not invalidate it: the
        // model list a signed-out run already fetched is the same list this key
        // sees. Clearing it here used to race the catalog fetch and leave the
        // index empty behind a populated model list, which made every request
        // fail as "not in the catalog". Only a stale error is dropped.
        self.write_state().error = None;
    }

    fn readiness(&self) -> Option<String> {
        // A published catalog outlives the credential: before signing in the
        // free models are already listed, so the note is about the request the
        // user is about to make, not about a missing capability.
        if !self.is_signed_in() {
            return Some(
                "not signed in: /login sends requests (free models are listed without it)"
                    .to_string(),
            );
        }
        let error = self.read().error.clone();
        error.map(|error| format!("the last catalog refresh failed: {error}"))
    }

    async fn verify_credential(&self, credential: &Credential) -> Result<(), String> {
        self.verify_with(&credential.secret, CancellationToken::new())
            .await
            .map_err(|error| match error {
                ProviderError::Auth { message } => format!("the key was rejected: {message}"),
                other => format!("the key could not be verified: {other}"),
            })
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let route = Route::from_api_format(&request.model.api_format).ok_or_else(|| {
            ProviderError::Other(format!(
                "unsupported api format `{}`",
                request.model.api_format
            ))
        })?;
        let entry = {
            let state = self.read();
            state.index.get(&request.model.id.model).cloned()
        };
        let Some(entry) = entry else {
            return Err(ProviderError::UnsupportedModel {
                model: request.model.id.model.clone(),
                message: "model is not in the current Command Code catalog".to_string(),
            });
        };
        if !entry.serves(route) {
            let served = entry
                .endpoints
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ProviderError::UnsupportedModel {
                model: request.model.id.model.clone(),
                message: format!(
                    "the catalog does not serve `{}` on `{}` (advertised: {served})",
                    request.model.id.model,
                    route.catalog_path()
                ),
            });
        }
        self.check_cost_safety(&entry.info)?;

        let body = match route {
            Route::ChatCompletions => chat::body(&request, true),
            Route::Responses => responses::body(&request, true),
            Route::Messages => messages::body(&request, true),
        };
        let bytes = serde_json::to_vec(&body).map_err(|error| {
            ProviderError::Other(format!("could not serialize request: {error}"))
        })?;
        if bytes.len() > self.config.body_limit_bytes {
            return Err(ProviderError::RequestTooLarge {
                message: format!(
                    "the serialized request is {} bytes, over the {} byte limit; drop earlier images or compact the transcript",
                    bytes.len(),
                    self.config.body_limit_bytes
                ),
            });
        }

        let events =
            open_sse_with(|| self.request(route, &body), &cancel, classify_failure).await?;
        let template = message_template(&request);
        Ok(match route {
            Route::ChatCompletions => chat::stream(events, template),
            Route::Responses => responses::stream(events, template),
            Route::Messages => messages::stream(events, template),
        })
    }

    async fn account_credits(&self, _cancel: CancellationToken) -> Option<AccountCredits> {
        None
    }

    fn credits_capability(&self) -> CreditsCapability {
        // The provider API exposes no balance endpoint; reporting zero would be
        // a fabrication, so the harness shows "unavailable".
        CreditsCapability::Unavailable
    }
}

fn message_template(request: &CompletionRequest) -> AssistantMessage {
    AssistantMessage::pending(
        request.model.api_format.clone(),
        request.model.id.provider.clone(),
        request.model.id.model.clone(),
        request.thinking_level,
    )
}

/// Catalog response wrapper tolerant of a bare array.
#[derive(Deserialize)]
#[serde(untagged)]
enum CatalogBody {
    Envelope(RawCatalog),
    Bare(Vec<crate::catalog::RawModel>),
}

/// Fetches and parses the catalog endpoint.
pub async fn fetch_catalog(
    client: &Client,
    config: &Config,
    cancel: &CancellationToken,
) -> Result<RawCatalog, ProviderError> {
    let mut request = client.get(&config.models_url);
    if let Some(key) = config.key() {
        request = request.bearer_auth(key);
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
        return Err(classify_failure(status.as_u16(), &body));
    }
    match serde_json::from_str::<CatalogBody>(&body) {
        Ok(CatalogBody::Envelope(catalog)) => Ok(catalog),
        Ok(CatalogBody::Bare(models)) => Ok(RawCatalog { data: models }),
        Err(error) => Err(ProviderError::Protocol(format!(
            "the Command Code catalog is not valid JSON: {error}"
        ))),
    }
}

/// Classifies a failed response, with this gateway's own rule first.
///
/// The shared table in the SDK's provider transport knows the generic statuses. A
/// zero-data-retention refusal arrives as a 422 with a gateway-specific code;
/// recognising that code is a fact about Command Code, so it is stated here
/// rather than in the shared layer. The wording says what the user has to do,
/// because the gateway refused for a policy reason rather than for a bad request.
#[must_use]
pub fn classify_failure(status: u16, body: &str) -> ProviderError {
    classify_with(status, body, |status, parsed| {
        (status == 422 && parsed.code.as_deref() == Some(ZDR_REFUSAL_CODE)).then(|| {
            ProviderError::Refused {
                code: parsed.code.clone(),
                model: None,
                message: format!(
                    "zero-data-retention routing was requested and no capable upstream serves \
                     this model, so the request was refused rather than sent without it \
                     ({})",
                    parsed.message
                ),
            }
        })
    })
}

/// The model used when `CMD_MODEL` names none.
///
/// It is the project's default and must stay a verified-free model, because the
/// automatic choice may not spend money: the free-model rule is checked again in
/// [`select_model`], so a catalog that stops pricing it free falls back to the
/// first free model instead of silently calling it.
pub const PREFERRED_MODEL: &str = "stealth/glyph-cluster:free";

/// Chooses the model for this provider.
///
/// The free-model rule is enforced here, once, before any request can be built:
/// a pinned model must be verifiably free unless `allow_paid` is set, and the
/// automatic choice only ever considers verified-free models, preferring
/// [`PREFERRED_MODEL`].
pub fn select_model(
    catalog: &[CatalogModel],
    requested: Option<&str>,
    allow_paid: bool,
) -> Result<Option<ModelId>, ExtensionError> {
    if let Some(requested) = requested {
        let Some(entry) = catalog
            .iter()
            .find(|model| model.info.id.model == requested)
        else {
            return Err(ExtensionError::config(format!(
                "CMD_MODEL={requested} is not in the Command Code catalog"
            )));
        };
        if entry.info.cost_class != CostClass::VerifiedFree && !allow_paid {
            return Err(ExtensionError::config(format!(
                "CMD_MODEL={requested} is not verifiably free (cost class {:?}); \
                 refusing to send requests. Set CMD_ALLOW_PAID=1 to allow it, or pick one of: {}",
                entry.info.cost_class,
                free_model_ids(catalog).join(", ")
            )));
        }
        return Ok(Some(entry.info.id.clone()));
    }

    Ok(preferred_free_model(catalog).map(|model| model.info.id.clone()))
}

/// The free model to use when the caller pinned none.
///
/// [`PREFERRED_MODEL`] wins while the catalog still classifies it free;
/// otherwise the first verified-free entry is used, so a catalog that drops or
/// reprices the default keeps working without a rebuild.
#[must_use]
pub fn preferred_free_model(catalog: &[CatalogModel]) -> Option<&CatalogModel> {
    catalog
        .iter()
        .find(|model| model.info.id.model == PREFERRED_MODEL && verified_free(&model.info))
        .or_else(|| catalog.iter().find(|model| verified_free(&model.info)))
}

/// Ids of every verifiably free model, for error messages and diagnostics.
#[must_use]
pub fn free_model_ids(catalog: &[CatalogModel]) -> Vec<String> {
    catalog
        .iter()
        .filter(|model| verified_free(&model.info))
        .map(|model| model.info.id.model.clone())
        .collect()
}

/// Shared handle type used by the extension.
pub type SharedProvider = std::sync::Arc<dyn Provider>;

/// The pasted-key method: one concealed field, verified by the caller.
fn api_key_method() -> AuthMethod {
    AuthMethod::new(
        "api-key",
        "Sign in with an API key",
        AuthMethodKind::ApiKey,
        |interaction| {
            Box::pin(async move {
                let spec = TextSpec::new("API key")
                    .secret()
                    .with_placeholder("user_…")
                    .described(
                        "Paste a key from the Command Code Studio, or the one `cmd login` stored.",
                    );
                let request = InteractionRequest::text(
                    harness_sdk::InteractionOrigin::new("/login"),
                    "Command Code API key",
                    spec,
                );
                let outcome = interaction.ask(request).await?;
                if let Some(answer) = outcome.answer()
                    && let harness_sdk::InteractionAnswer::Text { value } = answer
                    && !value.trim().is_empty()
                {
                    return Ok(Credential::new(
                        harness_sdk::ProviderId::new(crate::config::PROVIDER_ID),
                        "api-key",
                        value.trim(),
                    )
                    .labelled("pasted API key"));
                }
                Err(HarnessError::Message(
                    "the login was cancelled before a key was entered".to_string(),
                ))
            })
        },
    )
    .described("A key from the Command Code Studio, or the one the official CLI stores.")
}

/// The browser method.
///
/// Command Code's sign-in is a browser authorization that lands as an API key in
/// the vendor CLI's auth file (the same flow `cmd login` runs). The endpoint is
/// not public, so this starts the vendor CLI, waits for the file to appear, and
/// reports progress while the user approves in the browser.
fn oauth_method() -> AuthMethod {
    AuthMethod::new(
        "oauth",
        "Sign in with a browser",
        AuthMethodKind::Browser,
        |interaction| {
            Box::pin(async move {
                let path = crate::config::cli_credential_path();
                let shown = path.as_ref().map_or_else(
                    || "the Command Code auth file".to_string(),
                    |path| path.display().to_string(),
                );
                // A previous run may have finished the browser step already.
                if let Some(secret) = crate::config::cli_credential() {
                    return Ok(oauth_credential(secret));
                }
                interaction.progress("opening the Command Code sign-in in your browser");
                if !crate::config::start_browser_login() {
                    return Err(HarnessError::Message(
                        "the Command Code CLI was not found, so the browser sign-in cannot start. \
                         Install it with `npm i -g command-code`, then try again, or sign in \
                         with an API key instead."
                            .to_string(),
                    ));
                }
                // Two minutes is enough to approve in a browser and short enough
                // that a closed window is reported instead of waiting forever.
                for _ in 0..crate::config::BROWSER_LOGIN_ATTEMPTS {
                    tokio::time::sleep(crate::config::BROWSER_LOGIN_INTERVAL).await;
                    if let Some(secret) = crate::config::cli_credential() {
                        return Ok(oauth_credential(secret));
                    }
                }
                Err(HarnessError::Message(format!(
                    "the browser sign-in did not finish within two minutes: no credential \
                     appeared in {shown}. Finish the approval in the browser, or sign in with \
                     an API key instead."
                )))
            })
        },
    )
    .described("Opens the browser sign-in; the key lands in the CLI's auth file.")
}

fn oauth_credential(secret: String) -> Credential {
    Credential::new(
        harness_sdk::ProviderId::new(crate::config::PROVIDER_ID),
        "oauth",
        secret,
    )
    .labelled("Command Code account")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{RawModel, to_catalog_model};
    use serde_json::json;

    fn catalog() -> Vec<CatalogModel> {
        let entries = [
            RawModel {
                id: "paid-model".into(),
                name: Some("Paid".into()),
                context_length: Some(1000),
                supported_endpoints: Some(vec!["/chat/completions".into()]),
                ..RawModel::default()
            },
            RawModel {
                id: "free-model:free".into(),
                name: Some("Free".into()),
                context_length: Some(2000),
                supported_endpoints: Some(vec!["/chat/completions".into()]),
                ..RawModel::default()
            },
        ];
        entries
            .iter()
            .filter_map(|entry| {
                to_catalog_model(
                    entry,
                    "https://api.example/provider/v1",
                    "https://api.example/provider",
                )
            })
            .collect()
    }

    /// A catalog whose free entries can be listed in any order.
    fn catalog_with(ids: &[&str]) -> Vec<CatalogModel> {
        ids.iter()
            .filter_map(|id| {
                let entry = RawModel {
                    id: (*id).to_string(),
                    supported_endpoints: Some(vec!["/chat/completions".into()]),
                    ..RawModel::default()
                };
                to_catalog_model(
                    &entry,
                    "https://api.example/provider/v1",
                    "https://api.example/provider",
                )
            })
            .collect()
    }

    #[test]
    fn auto_selection_picks_a_verified_free_model() {
        let selected = select_model(&catalog(), None, false).expect("selection works");
        assert_eq!(
            selected.map(|id| id.model),
            Some("free-model:free".to_string())
        );
    }

    #[test]
    fn the_preferred_model_wins_over_an_earlier_free_model() {
        let catalog = catalog_with(&["recursive/flint-v1.0:free", PREFERRED_MODEL]);
        assert_eq!(
            select_model(&catalog, None, false)
                .expect("selection works")
                .map(|id| id.model),
            Some(PREFERRED_MODEL.to_string()),
            "the project default is used even though flint is listed first"
        );
    }

    #[test]
    fn a_missing_or_repriced_default_falls_back_to_the_first_free_model() {
        let without_default = catalog_with(&["recursive/flint-v1.0:free"]);
        assert_eq!(
            select_model(&without_default, None, false)
                .expect("selection works")
                .map(|id| id.model),
            Some("recursive/flint-v1.0:free".to_string())
        );

        let repriced = catalog_with(&[PREFERRED_MODEL, "other-model:free"]);
        let mut repriced = repriced;
        repriced[0].info.cost_class = CostClass::Unknown;
        assert_eq!(
            preferred_free_model(&repriced).map(|model| model.info.id.model.clone()),
            Some("other-model:free".to_string()),
            "a default that is no longer free is never chosen automatically"
        );
    }

    #[test]
    fn unknown_model_is_rejected_with_the_free_list() {
        let error = select_model(&catalog(), Some("nope"), false).expect_err("unknown");
        let text = error.to_string();
        assert!(text.contains("not in the Command Code catalog"));
    }

    #[test]
    fn unknown_pricing_is_refused_without_the_opt_in() {
        let error = select_model(&catalog(), Some("paid-model"), false).expect_err("refused");
        let text = error.to_string();
        assert!(text.contains("not verifiably free"));
        assert!(text.contains("CMD_ALLOW_PAID=1"));
        assert!(text.contains("free-model:free"), "the free list is shown");
    }

    #[test]
    fn explicit_opt_in_allows_an_unknown_model() {
        let selected = select_model(&catalog(), Some("paid-model"), true).expect("allowed");
        assert_eq!(selected.map(|id| id.model), Some("paid-model".to_string()));
    }

    #[test]
    fn no_free_model_yields_no_default() {
        let paid = catalog()
            .into_iter()
            .filter(|model| !model.info.id.model.contains(":free"))
            .collect::<Vec<_>>();
        assert_eq!(select_model(&paid, None, false).expect("scan"), None);
    }

    #[test]
    fn cost_safety_is_checked_again_at_request_time() {
        let config = Config::new("key", "https://api.example");
        let catalog = catalog();
        let provider = CommandCodeProvider::new(config, &catalog, None);
        let model = provider
            .catalog()
            .into_iter()
            .find(|model| model.id.model == "paid-model")
            .expect("the paid model");
        let error = provider.check_cost_safety(&model).expect_err("refused");
        assert!(error.to_string().contains("CMD_ALLOW_PAID"));
    }

    #[test]
    fn endpoints_follow_the_route() {
        let catalog = catalog();
        let provider =
            CommandCodeProvider::new(Config::new("key", "https://api.example"), &catalog, None);
        assert_eq!(
            provider.endpoint(Route::ChatCompletions),
            "https://api.example/provider/v1/chat/completions"
        );
        assert_eq!(
            provider.endpoint(Route::Responses),
            "https://api.example/provider/v1/responses"
        );
        assert_eq!(
            provider.endpoint(Route::Messages),
            "https://api.example/provider/v1/messages"
        );
    }

    #[test]
    fn bare_catalog_arrays_are_accepted() {
        let body = json!([{"id": "x", "supported_endpoints": ["/chat/completions"]}]);
        let parsed: CatalogBody = serde_json::from_value(body).expect("parses");
        match parsed {
            CatalogBody::Bare(models) => assert_eq!(models.len(), 1),
            CatalogBody::Envelope(_) => panic!("expected a bare array"),
        }
    }

    /// The retry policy is the shared one, not a vendor copy: a provider that
    /// declared its own bounds would advertise tuning that never happens.
    #[test]
    fn retry_delay_comes_from_the_shared_policy() {
        use harness_sdk::provider::transport::sse::{MAX_RETRY_AFTER, retry_delay};
        assert_eq!(retry_delay(0, None), std::time::Duration::from_millis(250));
        assert_eq!(
            retry_delay(2, Some(std::time::Duration::from_secs(60))),
            MAX_RETRY_AFTER
        );
        assert_eq!(
            retry_delay(1, Some(std::time::Duration::from_millis(10))),
            std::time::Duration::from_millis(10)
        );
    }
}
