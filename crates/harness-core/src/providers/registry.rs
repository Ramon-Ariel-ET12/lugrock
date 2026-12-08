//! Provider registry: the indirection that lets the harness select a model
//! without knowing any provider implementation.
//!
//! The registry is also the single source of truth for the model catalog. Each
//! provider's models are cached here with their freshness, last error and last
//! successful fetch time; a failed refresh keeps the previous models instead of
//! emptying the catalog, and one unavailable provider never blocks another.

use std::sync::Arc;
use std::sync::RwLock;

use crate::api::{
    CatalogRefreshReport, ExtensionError, HarnessError, ModelCatalog, ModelId, ModelInfo, Provider,
    ProviderCatalog, ProviderMetadata, ProviderStream, now_millis,
};
use crate::providers::catalog::ProviderCache;

/// Providers contributed by extensions, in registration order.
#[derive(Debug, Default)]
pub struct ProviderRegistry {
    providers: RwLock<Vec<Arc<ProviderCache>>>,
}

impl ProviderRegistry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a provider. Duplicate provider ids are rejected.
    pub fn register(&self, provider: Arc<dyn Provider>) -> Result<(), ExtensionError> {
        let metadata = provider.metadata();
        let mut providers = self.lock_write();
        if providers
            .iter()
            .any(|existing| existing.metadata().id == metadata.id)
        {
            return Err(ExtensionError::DuplicateProvider {
                id: metadata.id.to_string(),
            });
        }
        providers.push(Arc::new(ProviderCache::new(provider, metadata)));
        Ok(())
    }

    /// Removes a provider, used to roll back a failed extension.
    pub fn unregister(&self, provider_id: &str) {
        self.lock_write()
            .retain(|entry| entry.metadata().id.as_str() != provider_id);
    }

    /// Metadata of every registered provider, in registration order.
    #[must_use]
    pub fn metadata(&self) -> Vec<ProviderMetadata> {
        self.lock().iter().map(|p| p.metadata().clone()).collect()
    }

    /// True when no provider is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Every model every provider offers, in registration order.
    ///
    /// Providers are loaded concurrently; a provider that fails contributes no
    /// models and does not delay the others beyond its own request.
    pub async fn models(&self) -> Vec<ModelInfo> {
        let providers = self.lock().iter().cloned().collect::<Vec<_>>();
        let results = futures::future::join_all(providers.iter().map(|p| p.models())).await;
        results.into_iter().flatten().collect()
    }

    /// One provider's catalog, loading it on first use.
    pub async fn provider_models(&self, provider_id: &str) -> Vec<ModelInfo> {
        let entry = self.provider_entry(provider_id);
        match entry {
            Some(entry) => entry.models().await,
            None => Vec::new(),
        }
    }

    /// The complete catalog snapshot, loading any provider not yet loaded.
    pub async fn catalog(&self) -> ModelCatalog {
        let providers = self.lock().iter().cloned().collect::<Vec<_>>();
        futures::future::join_all(providers.iter().map(|p| p.load_once())).await;
        self.snapshot()
    }

    /// The current catalog snapshot without any network request.
    #[must_use]
    pub fn snapshot(&self) -> ModelCatalog {
        ModelCatalog {
            generated_at: now_millis(),
            providers: self
                .lock()
                .iter()
                .map(|provider| provider.catalog())
                .collect(),
        }
    }

    /// One provider's current catalog without a network request.
    #[must_use]
    pub fn provider_snapshot(&self, provider_id: &str) -> Option<ProviderCatalog> {
        self.lock()
            .iter()
            .find(|p| p.metadata().id.as_str() == provider_id)
            .map(|provider| provider.catalog())
    }

    /// Refreshes one provider, or every provider when `provider_id` is `None`.
    pub async fn refresh(
        &self,
        provider_id: Option<&str>,
    ) -> Result<CatalogRefreshReport, HarnessError> {
        let entries = self.lock().iter().cloned().collect::<Vec<_>>();
        let results = match provider_id {
            Some(id) => {
                let entry = entries
                    .into_iter()
                    .find(|entry| entry.metadata().id.as_str() == id)
                    .ok_or_else(|| HarnessError::NoProvider(id.to_string()))?;
                vec![entry.refresh().await]
            }
            None => futures::future::join_all(entries.iter().map(|entry| entry.refresh())).await,
        };
        Ok(CatalogRefreshReport {
            generated_at: now_millis(),
            providers: results,
        })
    }

    /// Resolves a model id to its provider and metadata.
    pub async fn find_model(&self, id: &ModelId) -> Option<(Arc<dyn Provider>, ModelInfo)> {
        let entry = self
            .lock()
            .iter()
            .find(|p| p.metadata().id == id.provider)
            .cloned()?;
        let model = entry
            .models()
            .await
            .into_iter()
            .find(|model| model.id == *id)?;
        Some((entry.provider().clone(), model))
    }

    /// The provider that owns `provider_id`, without resolving a model.
    #[must_use]
    pub fn provider(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.provider_entry(provider_id)
            .map(|entry| entry.provider().clone())
    }

    fn provider_entry(&self, provider_id: &str) -> Option<Arc<ProviderCache>> {
        self.lock()
            .iter()
            .find(|p| p.metadata().id.as_str() == provider_id)
            .cloned()
    }

    /// Provider-chosen default model, first registration wins.
    ///
    /// The catalog is loaded first, so a provider that derives its choice from
    /// the models it just published (the verified-free rule) sees them. The
    /// fallback to the first model honours [`Provider::is_auto_selectable`], so
    /// an unattended selection cannot spend money a provider refused to spend.
    pub async fn default_model(&self) -> Option<ModelInfo> {
        let providers = self.lock().iter().cloned().collect::<Vec<_>>();
        for provider in providers {
            let provider_impl = provider.provider();
            let models = provider.models().await;
            if let Some(preferred) = provider_impl.default_model()
                && let Some(model) = models
                    .iter()
                    .find(|model| model.id == preferred && provider_impl.is_auto_selectable(model))
            {
                return Some(model.clone());
            }
            if let Some(first) = models
                .iter()
                .find(|model| provider_impl.is_auto_selectable(model))
            {
                return Some(first.clone());
            }
            if provider_impl.default_model().is_some() {
                tracing::warn!(
                    provider = %provider.metadata().id,
                    "provider default model is not selectable; ignoring"
                );
            }
        }
        None
    }

    /// Opens a stream for `request` through the provider that owns the model.
    pub async fn stream(
        &self,
        request: crate::api::CompletionRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderStream, crate::api::ProviderError> {
        let provider = self
            .provider(request.model.id.provider.as_str())
            .ok_or_else(|| {
                crate::api::ProviderError::Other(format!(
                    "provider not registered: {}",
                    request.model.id.provider
                ))
            })?;
        provider.stream(request, cancel).await
    }

    fn lock(&self) -> std::sync::RwLockReadGuard<'_, Vec<Arc<ProviderCache>>> {
        self.providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<Arc<ProviderCache>>> {
        self.providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
