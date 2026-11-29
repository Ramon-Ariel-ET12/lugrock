//! Command Code provider extension for the Rust agent harness.
//!
//! This crate is an external extension: the harness core imports nothing from
//! it, it depends only on `harness-api`, and it registers its provider through
//! the public extension contract.
//!
//! Cost safety is part of the contract, not a nicety: the live catalog publishes
//! no prices, so a model is treated as free only when the provider says so (a
//! `:free` id suffix, or a published zero price). Anything else is `Unknown`, is
//! never selected automatically, and is refused at request time unless the
//! caller sets `CMD_ALLOW_PAID=1`.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod config;
pub mod error;
pub mod partial;
pub mod protocol;
pub mod provider;
pub mod usage;

use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest, HarnessExtension,
};

use crate::config::Config;
use crate::provider::CommandCodeProvider;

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
        let provider = CommandCodeProvider::load(self.config.clone()).await?;
        tracing::info!(
            models = provider.catalog().len(),
            selected = provider
                .selected_model()
                .map_or("none".to_string(), |model| model.model.clone()),
            zdr = self.config.zdr,
            "Command Code provider ready"
        );
        context.register_provider(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::ExtensionManifest;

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
