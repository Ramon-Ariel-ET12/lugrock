//! The per-provider catalog cache and its refresh policy.
//!
//! The registry is the single source of truth for models, and this module is the
//! cache behind each provider in it:
//!
//! * a catalog is fetched once on first use, and again on an explicit refresh;
//! * a failed refresh keeps the previous models (stale is never empty);
//! * a provider that never answers is cut off after a bounded timeout, so one
//!   broken provider cannot hold up the others;
//! * duplicate ids are dropped with the first one kept, and the count is
//!   reported so the interface can say what happened.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::RwLock;

use crate::api::{
    CatalogStatus, ModelInfo, Provider, ProviderError, ProviderMetadata, ProviderRefresh,
    Timestamp, now_millis,
};

/// Longest the engine waits for one provider's catalog before treating it as
/// unavailable. A provider that hangs must not hold up the whole application.
pub const CATALOG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Cached catalog of one provider.
#[derive(Default)]
struct CatalogData {
    models: Vec<ModelInfo>,
    fetched_at: Option<Timestamp>,
    loaded: bool,
    error: Option<String>,
}

/// One provider with its cached catalog.
pub struct ProviderCache {
    provider: Arc<dyn Provider>,
    metadata: ProviderMetadata,
    data: RwLock<CatalogData>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ProviderCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderCache")
            .field("id", &self.metadata.id)
            .field(
                "models",
                &self.data.read().map_or(0, |data| data.models.len()),
            )
            .finish_non_exhaustive()
    }
}

impl ProviderCache {
    /// Wraps a registered provider.
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, metadata: ProviderMetadata) -> Self {
        Self {
            provider,
            metadata,
            data: RwLock::new(CatalogData::default()),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// The provider this cache belongs to.
    #[must_use]
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    /// The provider's static metadata.
    #[must_use]
    pub fn metadata(&self) -> &ProviderMetadata {
        &self.metadata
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
    pub async fn models(&self) -> Vec<ModelInfo> {
        self.load_once().await;
        self.read().models.clone()
    }

    /// Fetches the catalog only when it has never been loaded.
    pub async fn load_once(&self) {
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
    pub async fn refresh(&self) -> ProviderRefresh {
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
            Err(_) => Err(ProviderError::Transport(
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

    /// The catalog as of now, without a network request.
    #[must_use]
    pub fn status(&self) -> CatalogStatus {
        let data = self.read();
        if !data.loaded {
            CatalogStatus::NotLoaded
        } else if data.error.is_some() {
            if data.models.is_empty() {
                CatalogStatus::Unavailable
            } else {
                CatalogStatus::Stale
            }
        } else {
            CatalogStatus::Ready
        }
    }

    /// The cached models and their freshness, without a network request.
    #[must_use]
    pub fn snapshot(
        &self,
    ) -> (
        Vec<ModelInfo>,
        CatalogStatus,
        Option<Timestamp>,
        Option<String>,
    ) {
        let data = self.read();
        (
            data.models.clone(),
            self.status(),
            data.fetched_at,
            data.error.clone(),
        )
    }

    /// The catalog as one interface-facing row.
    #[must_use]
    pub fn catalog(&self) -> crate::api::ProviderCatalog {
        let (models, status, fetched_at, error) = self.snapshot();
        crate::api::ProviderCatalog {
            provider: self.metadata.clone(),
            models,
            status,
            fetched_at,
            error,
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
