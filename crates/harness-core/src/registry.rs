//! Provider registry: the indirection that lets the harness select a model
//! without knowing any provider implementation.

use std::sync::Arc;
use std::sync::RwLock;

use harness_api::{ExtensionError, ModelId, ModelInfo, Provider, ProviderMetadata, ProviderStream};
use tokio::sync::OnceCell;

/// One registered provider and its lazily discovered catalog.
pub struct RegisteredProvider {
    provider: Arc<dyn Provider>,
    metadata: ProviderMetadata,
    models: OnceCell<Vec<ModelInfo>>,
}

impl std::fmt::Debug for RegisteredProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredProvider")
            .field("id", &self.metadata.id)
            .finish_non_exhaustive()
    }
}

impl RegisteredProvider {
    async fn models(&self) -> &[ModelInfo] {
        self.models
            .get_or_init(|| async {
                match self
                    .provider
                    .discover_models(tokio_util::sync::CancellationToken::new())
                    .await
                {
                    Ok(models) => models,
                    Err(error) => {
                        tracing::warn!(
                            provider = %self.metadata.id,
                            %error,
                            "model discovery failed; provider contributes no models"
                        );
                        Vec::new()
                    }
                }
            })
            .await
    }
}

/// Providers contributed by extensions, in registration order.
#[derive(Debug, Default)]
pub struct ProviderRegistry {
    providers: RwLock<Vec<Arc<RegisteredProvider>>>,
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
            .any(|existing| existing.metadata.id == metadata.id)
        {
            return Err(ExtensionError::DuplicateProvider {
                id: metadata.id.to_string(),
            });
        }
        providers.push(Arc::new(RegisteredProvider {
            provider,
            metadata,
            models: OnceCell::new(),
        }));
        Ok(())
    }

    /// Removes a provider, used to roll back a failed extension.
    pub fn unregister(&self, provider_id: &str) {
        self.lock_write()
            .retain(|entry| entry.metadata.id.as_str() != provider_id);
    }

    /// Metadata of every registered provider, in registration order.
    #[must_use]
    pub fn metadata(&self) -> Vec<ProviderMetadata> {
        self.lock().iter().map(|p| p.metadata.clone()).collect()
    }

    /// True when no provider is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Every model every provider offers, in registration order.
    pub async fn models(&self) -> Vec<ModelInfo> {
        let providers = self.lock().iter().cloned().collect::<Vec<_>>();
        let mut models = Vec::new();
        for provider in providers {
            models.extend(provider.models().await.iter().cloned());
        }
        models
    }

    /// The catalog of one provider.
    pub async fn catalog(&self, provider_id: &str) -> Vec<ModelInfo> {
        let entry = self
            .lock()
            .iter()
            .find(|p| p.metadata.id.as_str() == provider_id)
            .cloned();
        match entry {
            Some(entry) => entry.models().await.to_vec(),
            None => Vec::new(),
        }
    }

    /// Resolves a model id to its provider and metadata.
    pub async fn find_model(&self, id: &ModelId) -> Option<(Arc<dyn Provider>, ModelInfo)> {
        let entry = self
            .lock()
            .iter()
            .find(|p| p.metadata.id == id.provider)
            .cloned()?;
        let model = entry
            .models()
            .await
            .iter()
            .find(|model| model.id == *id)
            .cloned()?;
        Some((entry.provider.clone(), model))
    }

    /// The provider that owns `provider_id`, without resolving a model.
    #[must_use]
    pub fn provider(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.lock()
            .iter()
            .find(|p| p.metadata.id.as_str() == provider_id)
            .map(|p| p.provider.clone())
    }

    /// Provider-chosen default model, first registration wins.
    pub async fn default_model(&self) -> Option<ModelInfo> {
        let providers = self.lock().iter().cloned().collect::<Vec<_>>();
        for provider in providers {
            if let Some(preferred) = provider.provider.default_model() {
                if let Some(model) = provider
                    .models()
                    .await
                    .iter()
                    .find(|model| model.id == preferred)
                {
                    return Some(model.clone());
                }
                tracing::warn!(
                    provider = %provider.metadata.id,
                    model = %preferred,
                    "provider default model is not in its catalog; ignoring"
                );
            }
            if let Some(first) = provider.models().await.first() {
                return Some(first.clone());
            }
        }
        None
    }

    /// Opens a stream for `request` through the provider that owns the model.
    pub async fn stream(
        &self,
        request: harness_api::CompletionRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderStream, harness_api::ProviderError> {
        let provider = self
            .provider(request.model.id.provider.as_str())
            .ok_or_else(|| {
                harness_api::ProviderError::Other(format!(
                    "provider not registered: {}",
                    request.model.id.provider
                ))
            })?;
        provider.stream(request, cancel).await
    }

    fn lock(&self) -> std::sync::RwLockReadGuard<'_, Vec<Arc<RegisteredProvider>>> {
        self.providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<Arc<RegisteredProvider>>> {
        self.providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
