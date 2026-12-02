//! Provider registry: the indirection that lets the harness select a model
//! without knowing any provider implementation.
//!
//! The registry is also the single source of truth for the model catalog. Each
//! provider's models are cached here with their freshness, last error and last
//! successful fetch time; a failed refresh keeps the previous models instead of
//! emptying the catalog, and one unavailable provider never blocks another.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::RwLock;

use harness_api::{
    CatalogRefreshReport, CatalogStatus, ExtensionError, HarnessError, ModelCatalog, ModelId,
    ModelInfo, Provider, ProviderCatalog, ProviderMetadata, ProviderRefresh, ProviderStream,
    Timestamp, now_millis,
};

/// Longest the core waits for one provider's catalog before treating it as
/// unavailable. A provider that hangs must not hold up the whole application.
const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cached catalog of one provider.
#[derive(Default)]
struct CatalogData {
    models: Vec<ModelInfo>,
    fetched_at: Option<Timestamp>,
    loaded: bool,
    error: Option<String>,
}

/// One registered provider, its metadata, and its cached catalog.
pub struct RegisteredProvider {
    provider: Arc<dyn Provider>,
    metadata: ProviderMetadata,
    data: RwLock<CatalogData>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for RegisteredProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredProvider")
            .field("id", &self.metadata.id)
            .field(
                "models",
                &self.data.read().map_or(0, |data| data.models.len()),
            )
            .finish_non_exhaustive()
    }
}

impl RegisteredProvider {
    fn new(provider: Arc<dyn Provider>, metadata: ProviderMetadata) -> Self {
        Self {
            provider,
            metadata,
            data: RwLock::new(CatalogData::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, CatalogData> {
        self.data
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, CatalogData> {
        self.data
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Current models, loading the catalog on first use.
    async fn models(&self) -> Vec<ModelInfo> {
        self.load_once().await;
        self.read().models.clone()
    }

    /// Fetches the catalog only when it has never been loaded.
    async fn load_once(&self) {
        if self.read().loaded {
            return;
        }
        let _guard = self.refresh_lock.lock().await;
        if self.read().loaded {
            return;
        }
        self.fetch(false).await;
    }

    /// Fetches the live catalog, keeping the previous models when it fails.
    async fn refresh(&self) -> ProviderRefresh {
        let started = std::time::Instant::now();
        let _guard = self.refresh_lock.lock().await;
        self.fetch_started(started, true).await
    }

    async fn fetch(&self, refresh: bool) -> ProviderRefresh {
        let started = std::time::Instant::now();
        self.fetch_started(started, refresh).await
    }

    async fn fetch_started(&self, started: std::time::Instant, refresh: bool) -> ProviderRefresh {
        let cancel = tokio_util::sync::CancellationToken::new();
        let request = async {
            if refresh {
                self.provider.refresh_models(cancel).await
            } else {
                // A provider may already hold the catalog it fetched during
                // `initialize`; asking it to discover first avoids a duplicate
                // startup request.
                self.provider.discover_models(cancel).await
            }
        };
        let result = match tokio::time::timeout(CATALOG_TIMEOUT, request).await {
            Ok(result) => result,
            Err(_) => Err(harness_api::ProviderError::Transport(
                "the model catalog did not answer within the timeout".to_string(),
            )),
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match result {
            Ok(models) => {
                let (models, duplicates) = deduplicate(models);
                let count = models.len();
                let mut data = self.write();
                data.models = models;
                data.fetched_at = Some(now_millis());
                data.loaded = true;
                data.error = None;
                if duplicates > 0 {
                    tracing::warn!(
                        provider = %self.metadata.id,
                        duplicates,
                        "provider published duplicate model ids; the first of each was kept"
                    );
                }
                tracing::debug!(
                    provider = %self.metadata.id,
                    models = count,
                    "model catalog refreshed"
                );
                ProviderRefresh::refreshed(self.metadata.id.clone(), count, duplicates, duration_ms)
            }
            Err(error) => {
                let message = error.to_string();
                tracing::warn!(
                    provider = %self.metadata.id,
                    %error,
                    "model catalog refresh failed; keeping the previous models"
                );
                let mut data = self.write();
                data.loaded = true;
                data.error = Some(message.clone());
                let kept = data.models.len();
                ProviderRefresh::failed(self.metadata.id.clone(), kept, duration_ms, message)
            }
        }
    }

    fn snapshot(&self) -> ProviderCatalog {
        let data = self.read();
        let status = if !data.loaded {
            CatalogStatus::NotLoaded
        } else if data.error.is_some() {
            if data.models.is_empty() {
                CatalogStatus::Unavailable
            } else {
                CatalogStatus::Stale
            }
        } else {
            CatalogStatus::Ready
        };
        ProviderCatalog {
            provider: self.metadata.clone(),
            models: data.models.clone(),
            status,
            fetched_at: data.fetched_at,
            error: data.error.clone(),
        }
    }
}

/// Keeps the first of each model id and counts the duplicates.
fn deduplicate(models: Vec<ModelInfo>) -> (Vec<ModelInfo>, usize) {
    let mut seen = HashSet::new();
    let mut kept = Vec::with_capacity(models.len());
    let mut duplicates = 0;
    for model in models {
        if seen.insert(model.id.clone()) {
            kept.push(model);
        } else {
            duplicates += 1;
        }
    }
    (kept, duplicates)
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
        providers.push(Arc::new(RegisteredProvider::new(provider, metadata)));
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
                .map(|provider| provider.snapshot())
                .collect(),
        }
    }

    /// One provider's current catalog without a network request.
    #[must_use]
    pub fn provider_snapshot(&self, provider_id: &str) -> Option<ProviderCatalog> {
        self.lock()
            .iter()
            .find(|p| p.metadata.id.as_str() == provider_id)
            .map(|provider| provider.snapshot())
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
                    .find(|entry| entry.metadata.id.as_str() == id)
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
            .find(|p| p.metadata.id == id.provider)
            .cloned()?;
        let model = entry
            .models()
            .await
            .into_iter()
            .find(|model| model.id == *id)?;
        Some((entry.provider.clone(), model))
    }

    /// The provider that owns `provider_id`, without resolving a model.
    #[must_use]
    pub fn provider(&self, provider_id: &str) -> Option<Arc<dyn Provider>> {
        self.provider_entry(provider_id)
            .map(|entry| entry.provider.clone())
    }

    fn provider_entry(&self, provider_id: &str) -> Option<Arc<RegisteredProvider>> {
        self.lock()
            .iter()
            .find(|p| p.metadata.id.as_str() == provider_id)
            .cloned()
    }

    /// Provider-chosen default model, first registration wins.
    pub async fn default_model(&self) -> Option<ModelInfo> {
        let providers = self.lock().iter().cloned().collect::<Vec<_>>();
        for provider in providers {
            if let Some(preferred) = provider.provider.default_model() {
                if let Some(model) = provider
                    .models()
                    .await
                    .into_iter()
                    .find(|model| model.id == preferred)
                {
                    return Some(model);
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
