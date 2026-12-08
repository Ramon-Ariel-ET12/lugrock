//! Command Code provider extension for the Rust agent harness.
//!
//! This crate is an external extension: the harness core imports nothing from
//! it, it depends only on `harness-sdk`, and it registers its provider through
//! the public extension contract. It declares a provider profile — endpoints,
//! catalog parser, authentication, cost and selection policies — and the engine's
//! `GenericProvider` runs HTTP, SSE, credentials, protocols and the catalog
//! lifecycle. This crate keeps only the vendor facts: catalog interpretation,
//! route choice, the external CLI login and the gateway's own refusal status.
//!
//! Cost safety is part of the contract, not a nicety: the live catalog publishes
//! no prices, so a model is treated as free only when the provider says so (a
//! `:free` id suffix, or a published zero price). Anything else is `Unknown`, is
//! never selected automatically, and is refused at request time unless the
//! caller sets `CMD_ALLOW_PAID=1`.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod config;
pub mod provider;

use std::sync::Arc;

use async_trait::async_trait;
use harness_sdk::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest, HarnessExtension,
};

pub use crate::config::Config;
pub use crate::provider::CommandCodeProvider;

/// Extension id, as required by the assignment.
pub const EXTENSION_ID: &str = "command-code-provider-no-official";

/// The extension: loads the catalog at initialization and registers one provider.
pub struct CommandCodeExtension {
    config: Config,
}

impl std::fmt::Debug for CommandCodeExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandCodeExtension")
            .field("models_url", &self.config.models_url)
            .field("zdr", &self.config.zdr)
            .field("model", &self.config.model)
            .finish_non_exhaustive()
    }
}

impl CommandCodeExtension {
    /// Builds the extension from the process environment.
    pub fn from_env() -> Result<Arc<Self>, ExtensionError> {
        Ok(Arc::new(Self {
            config: Config::from_env()?,
        }))
    }

    /// Builds the extension with an explicit configuration.
    #[must_use]
    pub fn with_config(config: Config) -> Arc<Self> {
        Arc::new(Self { config })
    }
}

/// The provider this extension contributes, ready to serve.
///
/// This is the whole extension: the in-process extension wraps it for the
/// composition binary, and the package binary hands it to the protocol server.
///
/// The credential can come from the environment, from the official CLI's auth
/// file, or from `/login` later in the run. None of them is required: without a
/// key the provider is the "sign in first" state rather than a failure, because
/// it is exactly what the user needs to sign in with.
///
/// # Errors
///
/// Fails when a configured run cannot establish its catalog (an outage), or when
/// the pinned model is absent or outside the free-model rule — real
/// configuration problems. A key that the catalog accepts but the request
/// rejects is reported by that request as `ProviderError::Auth`, not here: the
/// public catalog is not a validation endpoint.
pub async fn provider(mut config: Config) -> Result<CommandCodeProvider, ExtensionError> {
    let mut source = config.key().map(|_| "environment");
    if config.key().is_none()
        && let Some(secret) = config::cli_credential()
    {
        config.api_key = Some(secret);
        source = Some("the Command Code CLI auth file");
    }
    let provider = match CommandCodeProvider::load(config.clone()).await {
        Ok(provider) => provider,
        Err(error) if config.key().is_none() => {
            tracing::warn!(%error, "the Command Code catalog is unavailable");
            CommandCodeProvider::unavailable(config, error.to_string())
        }
        Err(error) => return Err(error),
    };
    if let Some(source) = source {
        tracing::debug!(credential = source, "credential source");
    }
    Ok(provider)
}

#[async_trait]
impl HarnessExtension for CommandCodeExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            EXTENSION_ID,
            "Command Code Provider (unofficial)",
            provider::VERSION,
            "Command Code models through the provider API, with free-model cost safety",
        )
        .with_capability(CapabilityKind::Provider)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        use harness_sdk::Provider as _;
        let provider = provider(self.config.clone()).await?;
        tracing::info!(
            models = provider.catalog().len(),
            signed_in = provider.is_signed_in(),
            credential = provider.credential_source(),
            readiness = provider.readiness().unwrap_or_else(|| "ready".to_string()),
            selected = provider
                .selected_model()
                .map_or("none".to_string(), |model| model.model.clone()),
            "Command Code provider ready"
        );
        context.register_provider(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_sdk::ExtensionManifest;

    #[test]
    fn manifest_matches_the_required_identity() {
        let extension =
            CommandCodeExtension::with_config(Config::new("key", "https://api.example"));
        let manifest = extension.manifest();
        assert_eq!(manifest.id, "command-code-provider-no-official");
        assert_eq!(manifest.name, "Command Code Provider (unofficial)");
        assert!(!manifest.version.is_empty());
        assert_eq!(manifest.capabilities, vec![CapabilityKind::Provider]);
        assert_eq!(
            manifest.description,
            "Command Code models through the provider API, with free-model cost safety"
        );
        let _: ExtensionManifest = manifest;
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use harness_sdk::{AuthMethodKind, Provider};

    fn provider(config: Config) -> Arc<CommandCodeProvider> {
        Arc::new(CommandCodeProvider::new_unpreloaded(config))
    }

    #[test]
    fn the_extension_offers_an_external_cli_flow_and_a_pasted_key() {
        let provider = provider(Config::new("key", "https://api.example"));
        let methods = provider.auth_methods();
        let ids = methods
            .iter()
            .map(|method| method.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["cli", "api-key"], "the CLI flow first, then paste");
        assert_eq!(methods[0].kind, AuthMethodKind::External);
        assert_eq!(methods[1].kind, AuthMethodKind::ApiKey);
        for method in &methods {
            assert!(!method.label.is_empty());
            assert!(
                method.description.is_some(),
                "{} explains itself",
                method.id
            );
        }
    }

    #[test]
    fn an_unconfigured_provider_says_it_needs_a_login_instead_of_failing() {
        let mut config = Config::new("unused", "https://api.example");
        config.api_key = None;
        let provider = provider(config);
        assert!(!provider.is_signed_in());
        let readiness = provider.readiness().expect("a reason");
        assert!(readiness.contains("/login"), "got: {readiness}");
        assert!(
            readiness.contains("free models are listed"),
            "the note says the catalog is usable without signing in: {readiness}"
        );
    }

    #[test]
    fn an_unconfigured_provider_still_offers_its_sign_in_methods() {
        let mut config = Config::new("unused", "https://api.example");
        config.api_key = None;
        let provider = provider(config);
        assert_eq!(provider.auth_methods().len(), 2);
    }

    #[test]
    fn a_signed_in_provider_has_nothing_to_report() {
        let provider = provider(Config::new("key", "https://api.example"));
        assert!(provider.is_signed_in());
        assert_eq!(provider.readiness(), None);
    }

    #[test]
    fn adopting_a_credential_replaces_the_key_and_keeps_the_public_catalog() {
        let mut config = Config::new("first", "https://api.example");
        config.api_key = None;
        let provider = provider(config);
        assert!(!provider.is_signed_in());
        provider.set_credential(harness_sdk::Credential::new(
            harness_sdk::ProviderId::new(crate::config::PROVIDER_ID),
            "api-key",
            "second",
        ));
        assert!(provider.is_signed_in());
        assert!(provider.readiness().is_none());
    }

    #[test]
    fn an_empty_credential_is_ignored_rather_than_adopted() {
        let provider = provider(Config::new("key", "https://api.example"));
        provider.set_credential(harness_sdk::Credential::new(
            harness_sdk::ProviderId::new(crate::config::PROVIDER_ID),
            "api-key",
            "   ",
        ));
        assert!(provider.is_signed_in());
    }

    #[test]
    fn the_cli_auth_file_is_read_in_the_shapes_it_is_written_in() {
        let dir = std::env::temp_dir().join(format!(
            "command-code-auth-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("auth.json");
        for (body, expected) in [
            (r#"{"apiKey":"a"}"#, Some("a")),
            (r#"{"api_key":"b"}"#, Some("b")),
            (r#"{"key":"c"}"#, Some("c")),
            (r#"{"token":"d"}"#, Some("d")),
            (r#""bare""#, Some("bare")),
            (r#"{"apiKey":""}"#, None),
            (r#"{"other":"x"}"#, None),
            (r#"{"apiKey":42}"#, None),
            ("not json", None),
        ] {
            std::fs::write(&path, body).expect("write");
            assert_eq!(
                crate::config::cli_credential_at(&path).as_deref(),
                expected,
                "for {body}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
