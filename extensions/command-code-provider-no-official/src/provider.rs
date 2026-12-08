//! The Command Code provider integration: vendor facts only.
//!
//! The engine runs the request. This module declares the endpoints, catalog
//! parser, cost rule, model selection and the gateway-specific refusal status,
//! then hands that profile to the engine's [`GenericProvider`]. The external CLI
//! sign-in and the zero-data-retention classification are the only behaviours
//! that cannot be expressed as data, and both stay here.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_sdk::provider::generic::{
    AuthScheme, AuthSpec, CatalogSpec, CostPolicy, GenericProvider, PastedKey, ProviderProfile,
    RouteDefinition, SelectionPolicy,
};
use harness_sdk::provider::transport::classify_with;
use harness_sdk::provider::transport::error::ErrorBody;
use harness_sdk::{
    AccountCredits, AuthMethod, AuthMethodKind, CompletionRequest, Credential, CreditsCapability,
    ExtensionError, ModelId, ModelInfo, Provider, ProviderError, ProviderMetadata, ProviderStream,
    Timestamp,
};
use tokio_util::sync::CancellationToken;

use crate::catalog::{CommandCodeCatalog, Route, provider_metadata};
use crate::config::{ANTHROPIC_VERSION, Config, ZDR_REFUSAL_CODE};

/// Extension version reported by provider metadata.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The model used when `CMD_MODEL` names none.
///
/// It is the project's default and must stay a verified-free model: the
/// automatic choice may not spend money, so the core's selection policy falls
/// back to the first verified-free entry when this one is dropped or repriced.
pub const PREFERRED_MODEL: &str = "stealth/glyph-cluster:free";

/// A Command Code provider, executing through the engine's generic pipeline.
pub struct CommandCodeProvider {
    inner: GenericProvider,
    config: Config,
}

impl std::fmt::Debug for CommandCodeProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandCodeProvider")
            .field("models", &self.catalog().len())
            .field("signed_in", &self.is_signed_in())
            .field("allow_paid", &self.config.allow_paid)
            .finish_non_exhaustive()
    }
}

impl CommandCodeProvider {
    /// Builds the provider without fetching the catalog.
    #[must_use]
    pub fn new_unpreloaded(config: Config) -> Self {
        Self {
            inner: GenericProvider::new(profile(&config)),
            config,
        }
    }

    /// Fetches the catalog and validates the pinned model.
    ///
    /// # Errors
    ///
    /// Fails when the catalog is unreachable or the pinned model is absent or
    /// not allowed by the free-model rule.
    pub async fn load(config: Config) -> Result<Self, ExtensionError> {
        let provider = Self::new_unpreloaded(config);
        provider
            .inner
            .preload()
            .await
            .map_err(|error| ExtensionError::initialize(error.to_string()))?;
        Ok(provider)
    }

    /// A provider that starts without a catalog, with the reason it has none.
    ///
    /// It is still registered so the interface can name it, say what is wrong
    /// and offer `/login`.
    #[must_use]
    pub fn unavailable(config: Config, reason: impl Into<String>) -> Self {
        Self {
            inner: GenericProvider::unavailable(profile(&config), reason),
            config,
        }
    }

    /// Models of the last successful catalog.
    #[must_use]
    pub fn catalog(&self) -> Vec<ModelInfo> {
        self.inner.catalog()
    }

    /// When the catalog was last fetched.
    #[must_use]
    pub fn fetched_at(&self) -> Option<Timestamp> {
        self.inner.fetched_at()
    }

    /// The model the selection policy currently chooses.
    #[must_use]
    pub fn selected_model(&self) -> Option<ModelId> {
        self.inner.selected_model()
    }

    /// Catalog entries with their routes, for diagnostics.
    #[must_use]
    pub fn routes(&self) -> BTreeMap<String, Route> {
        self.catalog()
            .into_iter()
            .filter_map(|model| {
                Route::from_api_format(&model.api_format).map(|route| (model.id.model, route))
            })
            .collect()
    }

    /// True when a credential is in force.
    #[must_use]
    pub fn is_signed_in(&self) -> bool {
        self.inner.is_signed_in()
    }

    /// Where the credential came from, for a log line. Never the secret.
    #[must_use]
    pub fn credential_source(&self) -> &'static str {
        if self.is_signed_in() {
            "a credential"
        } else {
            "none; run /login"
        }
    }
}

/// The provider declaration: every piece of Command Code that is data.
#[must_use]
pub fn profile(config: &Config) -> ProviderProfile {
    let route = |name: Route, base: &str| {
        let mut definition =
            RouteDefinition::new(name.api_format(), format!("{base}{}", name.path()));
        if let Some((header, value)) = config.zdr_header() {
            definition = definition.with_header(header, value);
        }
        definition
    };
    let messages = route(Route::Messages, &config.anthropic_base)
        .with_header("anthropic-version", ANTHROPIC_VERSION);

    // The list is public, but an account may see more; the engine attaches the
    // credential only when one exists, so a signed-out run still lists free
    // models.
    let catalog = CatalogSpec::new(
        &config.models_url,
        Arc::new(CommandCodeCatalog::new(
            &config.openai_base,
            &config.anthropic_base,
        )),
    )
    .authenticated();

    let mut auth = AuthSpec::bearer(["CMD_API_KEY", "COMMAND_CODE_API_KEY"])
        .with_scheme(AuthScheme::Bearer)
        .with_method(cli_method())
        .with_pasted_key(
            PastedKey::new("Sign in with an API key")
                .described(
                    "A key from the Command Code Studio, or the one the official CLI stores.",
                )
                .placeholder("user_…"),
        );
    if let Some(key) = config.key() {
        auth = auth.with_secret(key);
    }

    let mut selection = SelectionPolicy::verified_free_only()
        .with_preferred(PREFERRED_MODEL)
        .with_allow_paid(config.allow_paid);
    if let Some(model) = config.model.clone() {
        selection = selection.with_pinned(model);
    }

    let cost = CostPolicy::strict()
        .permissive(config.allow_paid)
        .with_hint(
            "Set CMD_ALLOW_PAID=1 to allow this request, or select a verifiably free model.",
        );

    ProviderProfile::new(provider_metadata(VERSION), catalog)
        .with_route(route(Route::ChatCompletions, &config.openai_base))
        .with_route(route(Route::Responses, &config.openai_base))
        .with_route(messages)
        .with_auth(auth)
        .with_cost(cost)
        .with_selection(selection)
        .with_body_limit(config.body_limit_bytes)
        .with_classifier(Arc::new(classify_refusal))
        .with_not_signed_in(
            "not signed in: /login sends requests (free models are listed without it)",
        )
}

#[async_trait]
impl Provider for CommandCodeProvider {
    fn metadata(&self) -> ProviderMetadata {
        self.inner.metadata()
    }

    async fn discover_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.inner.discover_models(cancel).await
    }

    async fn refresh_models(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.inner.refresh_models(cancel).await
    }

    fn default_model(&self) -> Option<ModelId> {
        self.inner.default_model()
    }

    fn selection_policy(&self) -> Option<harness_sdk::ModelSelection> {
        self.inner.selection_policy()
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        self.inner.auth_methods()
    }

    fn set_credential(&self, credential: Credential) {
        self.inner.set_credential(credential);
    }

    fn readiness(&self) -> Option<String> {
        self.inner.readiness()
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.inner.stream(request, cancel).await
    }

    async fn account_credits(&self, cancel: CancellationToken) -> Option<AccountCredits> {
        self.inner.account_credits(cancel).await
    }

    fn credits_capability(&self) -> CreditsCapability {
        self.inner.credits_capability()
    }
}

/// Classifies a failed response, with this gateway's own rule first.
///
/// The shared table knows the generic statuses. A zero-data-retention refusal
/// arrives as a 422 with a gateway-specific code; recognising it is a fact about
/// Command Code, so it stays here rather than in the shared layer.
pub fn classify_failure(status: u16, body: &str) -> ProviderError {
    classify_with(status, body, classify_refusal)
}

/// The zero-data-retention rule on its own, for the profile.
#[must_use]
pub fn classify_refusal(status: u16, parsed: &ErrorBody) -> Option<ProviderError> {
    (status == 422 && parsed.code.as_deref() == Some(ZDR_REFUSAL_CODE)).then(|| {
        ProviderError::Refused {
            code: parsed.code.clone(),
            model: None,
            message: format!(
                "zero-data-retention routing was requested and no capable upstream serves \
                 this model, so the request was refused rather than sent without it ({})",
                parsed.message
            ),
        }
    })
}

/// The external CLI sign-in: the vendor's own command opens the browser and
/// leaves the credential in its auth file. It is an `External` flow, not a
/// browser callback this process receives.
fn cli_method() -> AuthMethod {
    AuthMethod::new(
        "cli",
        "Sign in through the Command Code CLI",
        AuthMethodKind::External,
        |interaction| {
            Box::pin(async move {
                let path = crate::config::cli_credential_path();
                let shown = path.as_ref().map_or_else(
                    || "the Command Code auth file".to_string(),
                    |path| path.display().to_string(),
                );
                // A previous run may have finished the browser step already.
                if let Some(secret) = crate::config::cli_credential() {
                    return Ok(cli_credential(secret));
                }
                interaction.progress("opening the Command Code sign-in in your browser");
                if !crate::config::start_browser_login() {
                    return Err(harness_sdk::HarnessError::Message(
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
                        return Ok(cli_credential(secret));
                    }
                }
                Err(harness_sdk::HarnessError::Message(format!(
                    "the browser sign-in did not finish within two minutes: no credential \
                     appeared in {shown}. Finish the approval in the browser, or sign in with \
                     an API key instead."
                )))
            })
        },
    )
    .described("Runs the vendor CLI; its browser approval stores the key in the CLI's auth file.")
}

fn cli_credential(secret: String) -> Credential {
    Credential::new(
        harness_sdk::ProviderId::new(crate::config::PROVIDER_ID),
        "cli",
        secret,
    )
    .labelled("Command Code account")
}

/// Shared handle type used by the extension.
pub type SharedProvider = Arc<dyn Provider>;

#[cfg(test)]
mod tests {
    use super::*;
    use harness_sdk::ApiFormat;

    #[test]
    fn routes_are_built_from_the_configured_bases() {
        let config = Config::new("key", "https://api.example");
        let profile = profile(&config);
        let chat = profile.route_for(&ApiFormat::OpenAiChatCompletions);
        assert_eq!(
            chat.expect("chat route").url,
            "https://api.example/provider/v1/chat/completions"
        );
        let responses = profile.route_for(&ApiFormat::OpenAiResponses);
        assert_eq!(
            responses.expect("responses route").url,
            "https://api.example/provider/v1/responses"
        );
        let messages = profile.route_for(&ApiFormat::AnthropicMessages);
        assert_eq!(
            messages.expect("messages route").url,
            "https://api.example/provider/v1/messages"
        );
        assert!(
            messages
                .expect("messages route")
                .headers
                .iter()
                .any(|(name, _)| name == "anthropic-version"),
            "the Messages route declares its protocol version"
        );
    }

    #[test]
    fn zdr_is_a_declared_header_on_every_route() {
        let mut config = Config::new("key", "https://api.example");
        config.zdr = true;
        let profile = profile(&config);
        for protocol in [
            ApiFormat::OpenAiChatCompletions,
            ApiFormat::OpenAiResponses,
            ApiFormat::AnthropicMessages,
        ] {
            let route = profile.route_for(&protocol).expect("route");
            assert!(
                route.headers.iter().any(|(name, _)| name == "x-cmd-zdr"),
                "{protocol} carries the ZDR header"
            );
        }
    }

    #[test]
    fn the_free_rule_is_the_declared_selection_policy() {
        let profile = profile(&Config::new("key", "https://api.example"));
        assert!(profile.selection.require_verified_free);
        assert_eq!(
            profile.selection.preferred.as_deref(),
            Some(PREFERRED_MODEL)
        );
        assert!(!profile.selection.allow_paid);
    }

    #[test]
    fn the_zdr_status_is_classified_ahead_of_the_shared_table() {
        let error = classify_failure(
            422,
            r#"{"error":{"code":"cmd_zdr_no_providers","message":"no upstream"}}"#,
        );
        assert!(matches!(error, ProviderError::Refused { .. }));
        let generic = classify_failure(422, r#"{"error":{"message":"bad body"}}"#);
        assert!(matches!(generic, ProviderError::InvalidRequest { .. }));
    }
}
