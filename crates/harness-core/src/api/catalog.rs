//! The provider-agnostic model catalog.
//!
//! Providers publish [`super::ModelInfo`] descriptors through the
//! [`super::Provider`] contract. The core aggregates them into a
//! [`ModelCatalog`]: a serializable snapshot any frontend renders without
//! knowing which provider supplied a model, how it was discovered, or what its
//! API returns.
//!
//! Availability is tracked per provider ([`CatalogStatus`]) and kept separate
//! from a model's intrinsic capabilities: a provider that is temporarily
//! unreachable does not make its models lose a capability.

use serde::{Deserialize, Serialize};

use super::Timestamp;
use crate::api::ids::ProviderId;
use crate::api::model::{ApiFormat, Modality, ModelCapability, ModelId, ModelInfo};
use crate::api::provider::ProviderMetadata;

/// How fresh one provider's catalog is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogStatus {
    /// The catalog has not been fetched yet.
    #[default]
    NotLoaded,
    /// Fetched successfully; the models are current as of `fetched_at`.
    Ready,
    /// The last refresh failed, so the previously fetched models are retained.
    Stale,
    /// No catalog was ever fetched and the last attempt failed.
    Unavailable,
}

impl CatalogStatus {
    /// True when the provider contributes a usable catalog (fresh or stale).
    #[must_use]
    pub fn is_available(self) -> bool {
        matches!(self, Self::Ready | Self::Stale)
    }
}

/// One provider and the models it publishes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    /// Static provider metadata.
    pub provider: ProviderMetadata,
    /// Current descriptors, in the provider's own order.
    pub models: Vec<ModelInfo>,
    /// Freshness of this catalog.
    pub status: CatalogStatus,
    /// When the models were last fetched successfully.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<Timestamp>,
    /// Why the last refresh failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderCatalog {
    /// Builds a not-yet-loaded catalog.
    #[must_use]
    pub fn new(provider: ProviderMetadata) -> Self {
        Self {
            provider,
            models: Vec::new(),
            status: CatalogStatus::NotLoaded,
            fetched_at: None,
            error: None,
        }
    }

    /// True when this provider currently contributes models.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.status.is_available()
    }
}

/// A complete catalog snapshot across every registered provider.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelCatalog {
    /// When the snapshot was produced.
    pub generated_at: Timestamp,
    /// Providers in registration order.
    pub providers: Vec<ProviderCatalog>,
}

impl ModelCatalog {
    /// Every model of every provider, in provider registration order.
    #[must_use]
    pub fn models(&self) -> Vec<&ModelInfo> {
        self.providers
            .iter()
            .flat_map(|provider| provider.models.iter())
            .collect()
    }

    /// Number of models in the snapshot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.providers.iter().map(|p| p.models.len()).sum()
    }

    /// True when no provider published a model.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One provider's entry.
    #[must_use]
    pub fn provider(&self, provider_id: &str) -> Option<&ProviderCatalog> {
        self.providers
            .iter()
            .find(|entry| entry.provider.id.as_str() == provider_id)
    }

    /// Every model of one provider.
    #[must_use]
    pub fn by_provider(&self, provider_id: &str) -> Vec<&ModelInfo> {
        self.provider(provider_id)
            .map(|entry| entry.models.iter().collect())
            .unwrap_or_default()
    }

    /// Resolves a provider-scoped model id.
    #[must_use]
    pub fn find(&self, id: &ModelId) -> Option<&ModelInfo> {
        self.provider(id.provider.as_str())
            .and_then(|entry| entry.models.iter().find(|model| model.id == *id))
    }

    /// Resolves a stable identifier spelled `provider/model`.
    #[must_use]
    pub fn find_by_id(&self, value: &str) -> Option<&ModelInfo> {
        ModelId::parse(value).and_then(|id| self.find(&id))
    }

    /// Models matching every field of `query`.
    #[must_use]
    pub fn query(&self, query: &ModelCatalogQuery) -> Vec<&ModelInfo> {
        self.providers
            .iter()
            .filter(|entry| {
                query
                    .provider
                    .as_ref()
                    .is_none_or(|provider| entry.provider.id == *provider)
            })
            .flat_map(|entry| entry.models.iter())
            .filter(|model| {
                query
                    .protocol
                    .as_ref()
                    .is_none_or(|format| model.supports_protocol(format))
            })
            .filter(|model| {
                query
                    .modality
                    .as_ref()
                    .is_none_or(|modality| model.supported_modalities.contains(modality))
            })
            .filter(|model| {
                query
                    .capability
                    .is_none_or(|capability| model.capability(capability).is_supported())
            })
            .collect()
    }
}

/// A filter over a [`ModelCatalog`]. An absent field matches everything.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCatalogQuery {
    /// Only models of this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    /// Only models that answer on this protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ApiFormat>,
    /// Only models that accept this modality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<Modality>,
    /// Only models that explicitly support this capability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<ModelCapability>,
}

impl ModelCatalogQuery {
    /// Restricts the query to one provider.
    #[must_use]
    pub fn provider(mut self, provider: impl Into<ProviderId>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// Restricts the query to one protocol.
    #[must_use]
    pub fn protocol(mut self, format: ApiFormat) -> Self {
        self.protocol = Some(format);
        self
    }

    /// Restricts the query to one modality.
    #[must_use]
    pub fn modality(mut self, modality: Modality) -> Self {
        self.modality = Some(modality);
        self
    }

    /// Restricts the query to one capability.
    #[must_use]
    pub fn capability(mut self, capability: ModelCapability) -> Self {
        self.capability = Some(capability);
        self
    }
}

/// Outcome of refreshing one provider's catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRefresh {
    /// Provider that was refreshed.
    pub provider_id: ProviderId,
    /// True when the refresh replaced the catalog.
    pub refreshed: bool,
    /// Models the provider returned (after de-duplication), 0 on failure.
    pub models: usize,
    /// Duplicate model ids that were ignored.
    #[serde(default)]
    pub duplicates: usize,
    /// Models retained from the previous catalog on failure.
    #[serde(default)]
    pub kept_models: usize,
    /// How long the refresh took.
    pub duration_ms: u64,
    /// Failure text, when the refresh failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ProviderRefresh {
    /// A successful refresh.
    #[must_use]
    pub fn refreshed(
        provider_id: ProviderId,
        models: usize,
        duplicates: usize,
        duration_ms: u64,
    ) -> Self {
        Self {
            provider_id,
            refreshed: true,
            models,
            duplicates,
            kept_models: 0,
            duration_ms,
            error: None,
        }
    }

    /// A failed refresh that kept the previous models.
    #[must_use]
    pub fn failed(
        provider_id: ProviderId,
        kept_models: usize,
        duration_ms: u64,
        error: impl Into<String>,
    ) -> Self {
        Self {
            provider_id,
            refreshed: false,
            models: 0,
            duplicates: 0,
            kept_models,
            duration_ms,
            error: Some(error.into()),
        }
    }
}

/// Result of refreshing one provider or every provider.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CatalogRefreshReport {
    /// When the refresh finished.
    pub generated_at: Timestamp,
    /// One entry per provider that was asked.
    pub providers: Vec<ProviderRefresh>,
}

impl CatalogRefreshReport {
    /// Number of providers whose refresh failed.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.providers
            .iter()
            .filter(|provider| !provider.refreshed)
            .count()
    }

    /// True when every provider refreshed successfully.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.failed() == 0 && !self.providers.is_empty()
    }

    /// One provider's refresh entry.
    #[must_use]
    pub fn provider(&self, provider_id: &str) -> Option<&ProviderRefresh> {
        self.providers
            .iter()
            .find(|entry| entry.provider_id.as_str() == provider_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::model::{ModelCapabilities, Support};
    use crate::api::usage::CostClass;

    fn metadata(id: &str) -> ProviderMetadata {
        ProviderMetadata {
            id: ProviderId::new(id),
            display_name: id.to_string(),
            version: "1".into(),
        }
    }

    fn model(provider: &str, id: &str) -> ModelInfo {
        ModelInfo {
            id: ModelId::new(provider, id),
            display_name: id.to_string(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 1000,
            max_output_tokens: None,
            supports_reasoning: false,
            supported_modalities: vec![Modality::Text],
            supported_output_modalities: Vec::new(),
            pricing: None,
            cost_class: CostClass::Unknown,
            base_url: None,
            description: None,
            family: None,
            version: None,
            max_input_tokens: None,
            capabilities: ModelCapabilities::default(),
            supported_protocols: Vec::new(),
            provider_metadata: None,
        }
    }

    fn catalog() -> ModelCatalog {
        let mut vision = model("b", "image-model");
        vision.supported_modalities.push(Modality::Image);
        vision.capabilities.tool_calls = Support::Supported;
        vision.supported_protocols = vec![ApiFormat::OpenAiResponses];
        ModelCatalog {
            generated_at: 1,
            providers: vec![
                ProviderCatalog {
                    models: vec![model("a", "one")],
                    status: CatalogStatus::Ready,
                    fetched_at: Some(1),
                    ..ProviderCatalog::new(metadata("a"))
                },
                ProviderCatalog {
                    models: vec![vision],
                    status: CatalogStatus::Stale,
                    fetched_at: Some(1),
                    error: Some("offline".into()),
                    ..ProviderCatalog::new(metadata("b"))
                },
            ],
        }
    }

    #[test]
    fn queries_filter_by_provider_protocol_modality_and_capability() {
        let catalog = catalog();
        assert_eq!(catalog.len(), 2);
        assert_eq!(catalog.by_provider("a").len(), 1);

        let only_vision = catalog.query(
            &ModelCatalogQuery::default()
                .provider("b")
                .modality(Modality::Image),
        );
        assert_eq!(only_vision.len(), 1);
        assert_eq!(only_vision[0].id.model, "image-model");

        let responses =
            catalog.query(&ModelCatalogQuery::default().protocol(ApiFormat::OpenAiResponses));
        assert_eq!(responses.len(), 1);

        let tools =
            catalog.query(&ModelCatalogQuery::default().capability(ModelCapability::ToolCalls));
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].id.provider.as_str(), "b");
    }

    #[test]
    fn lookup_accepts_both_identifier_forms() {
        let catalog = catalog();
        assert!(catalog.find(&ModelId::new("a", "one")).is_some());
        assert!(catalog.find_by_id("a/one").is_some());
        assert!(catalog.find_by_id("a/missing").is_none());
        assert!(catalog.find_by_id("not-a-model").is_none());
    }

    #[test]
    fn a_provider_without_models_is_still_reported() {
        let catalog = ModelCatalog {
            generated_at: 1,
            providers: vec![ProviderCatalog::new(metadata("empty"))],
        };
        assert!(catalog.is_empty());
        assert_eq!(catalog.providers.len(), 1);
        assert_eq!(catalog.providers[0].status, CatalogStatus::NotLoaded);
    }

    #[test]
    fn reports_count_failures() {
        let report = CatalogRefreshReport {
            generated_at: 1,
            providers: vec![
                ProviderRefresh::refreshed(ProviderId::new("a"), 2, 1, 3),
                ProviderRefresh::failed(ProviderId::new("b"), 4, 5, "offline"),
            ],
        };
        assert_eq!(report.failed(), 1);
        assert!(!report.is_ok());
        assert_eq!(report.provider("b").map(|entry| entry.kept_models), Some(4));
    }
}
