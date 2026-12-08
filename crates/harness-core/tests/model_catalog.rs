//! The provider-agnostic model catalog through the public registry and harness
//! API: aggregation, filtering, refresh, stale retention and partial failure.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::api::{
    AccountCredits, ApiFormat, CapabilityKind, CatalogStatus, CompletionRequest, CostClass,
    CreditsCapability, ExtensionContext, ExtensionError, ExtensionManifest, FrontendApi,
    HarnessExtension, Modality, ModelCapability, ModelCatalogQuery, ModelId, ModelInfo,
    ModelPricing, Provider, ProviderError, ProviderMetadata, ProviderStream, Support,
};
use harness_core::{Harness, HarnessConfig, ProviderRegistry};
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn model(provider: &str, id: &str) -> ModelInfo {
    ModelInfo {
        id: ModelId::new(provider, id),
        display_name: format!("{provider} {id}"),
        api_format: ApiFormat::OpenAiChatCompletions,
        context_window: 100_000,
        max_output_tokens: Some(4_096),
        supports_reasoning: false,
        supported_modalities: vec![Modality::Text],
        pricing: None,
        cost_class: CostClass::VerifiedFree,
        base_url: Some(format!("https://{provider}.example")),
        ..ModelInfo::default()
    }
}

fn metadata(provider: &str) -> ProviderMetadata {
    ProviderMetadata {
        id: provider.into(),
        display_name: provider.to_uppercase(),
        version: "1.0".into(),
    }
}

/// A provider whose catalog and refresh behaviour the test controls.
struct TestProvider {
    metadata: ProviderMetadata,
    models: Mutex<Vec<ModelInfo>>,
    fail: AtomicBool,
    discovers: AtomicUsize,
    refreshes: AtomicUsize,
    default: Option<ModelId>,
    override_refresh: bool,
}

impl TestProvider {
    fn new(provider: &str, models: Vec<ModelInfo>) -> Arc<Self> {
        Arc::new(Self {
            metadata: metadata(provider),
            models: Mutex::new(models),
            fail: AtomicBool::new(false),
            discovers: AtomicUsize::new(0),
            refreshes: AtomicUsize::new(0),
            default: None,
            override_refresh: true,
        })
    }

    fn set_models(&self, models: Vec<ModelInfo>) {
        *self.models.lock().unwrap() = models;
    }

    fn fail_refresh(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }

    fn discovers(&self) -> usize {
        self.discovers.load(Ordering::SeqCst)
    }

    fn refreshes(&self) -> usize {
        self.refreshes.load(Ordering::SeqCst)
    }

    fn current(&self) -> Vec<ModelInfo> {
        self.models.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for TestProvider {
    fn metadata(&self) -> ProviderMetadata {
        self.metadata.clone()
    }

    async fn discover_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.discovers.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(ProviderError::Transport("catalog offline".into()));
        }
        Ok(self.current())
    }

    async fn refresh_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        if !self.override_refresh {
            return self.discover_models(_cancel).await;
        }
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(ProviderError::Transport("catalog offline".into()));
        }
        Ok(self.current())
    }

    fn default_model(&self) -> Option<ModelId> {
        self.default.clone()
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::Other("not used in this test".into()))
    }

    async fn account_credits(&self, _cancel: CancellationToken) -> Option<AccountCredits> {
        None
    }

    fn credits_capability(&self) -> CreditsCapability {
        CreditsCapability::Unavailable
    }
}

#[tokio::test]
async fn two_providers_publish_one_unified_catalog() {
    let registry = ProviderRegistry::new();
    let a = TestProvider::new("alpha", vec![model("alpha", "one"), model("alpha", "two")]);
    let mut vision = model("beta", "image-model");
    vision.supported_modalities.push(Modality::Image);
    vision.capabilities.tool_calls = Support::Supported;
    let b = TestProvider::new("beta", vec![vision]);
    registry.register(a.clone()).expect("alpha registers");
    registry.register(b.clone()).expect("beta registers");

    let catalog = registry.catalog().await;
    assert_eq!(catalog.len(), 3);
    assert_eq!(catalog.by_provider("alpha").len(), 2);
    assert_eq!(catalog.by_provider("beta").len(), 1);
    assert_eq!(
        catalog
            .provider("beta")
            .map(|entry| entry.provider.display_name.as_str()),
        Some("BETA")
    );

    let found = catalog
        .find(&ModelId::new("alpha", "two"))
        .expect("resolves by ModelId");
    assert_eq!(found.display_name, "alpha two");
    assert!(catalog.find_by_id("beta/image-model").is_some());
    assert!(catalog.find_by_id("beta/missing").is_none());

    let images = catalog.query(
        &ModelCatalogQuery::default()
            .provider("beta")
            .modality(Modality::Image),
    );
    assert_eq!(images.len(), 1);
    let tools = catalog.query(&ModelCatalogQuery::default().capability(ModelCapability::ToolCalls));
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].id.provider.as_str(), "beta");

    assert_eq!(
        a.discovers(),
        1,
        "the initial load asks discover_models once"
    );
    assert_eq!(a.refreshes(), 0, "the initial load is not a refresh");
    assert_eq!(
        catalog.providers[0].status,
        CatalogStatus::Ready,
        "a successful load is fresh"
    );
    assert!(catalog.providers[0].fetched_at.is_some());
    assert!(catalog.providers[0].error.is_none());
}

#[tokio::test]
async fn duplicate_model_ids_are_dropped_and_counted() {
    let registry = ProviderRegistry::new();
    let provider = TestProvider::new(
        "alpha",
        vec![
            model("alpha", "same"),
            model("alpha", "same"),
            model("alpha", "other"),
        ],
    );
    registry.register(provider).expect("registers");
    let catalog = registry.catalog().await;
    assert_eq!(catalog.len(), 2, "one of each id");
    let report = registry.refresh(Some("alpha")).await.expect("refresh");
    assert_eq!(report.providers[0].duplicates, 1);
    assert_eq!(report.providers[0].models, 2);
}

#[tokio::test]
async fn refresh_failure_keeps_the_previous_models_and_marks_them_stale() {
    let registry = ProviderRegistry::new();
    let provider = TestProvider::new("alpha", vec![model("alpha", "one")]);
    registry.register(provider.clone()).expect("registers");
    let catalog = registry.catalog().await;
    assert_eq!(catalog.len(), 1);
    let first_fetch = catalog.providers[0].fetched_at.expect("timestamp");

    provider.set_models(vec![model("alpha", "two")]);
    provider.fail_refresh(true);
    let report = registry.refresh(Some("alpha")).await.expect("refresh runs");
    assert_eq!(report.failed(), 1);
    assert_eq!(report.providers[0].kept_models, 1);

    let stale = registry.snapshot();
    assert_eq!(stale.providers[0].status, CatalogStatus::Stale);
    assert_eq!(stale.len(), 1, "the old model is still offered");
    assert_eq!(stale.models()[0].id.model, "one");
    assert_eq!(
        stale.providers[0].fetched_at,
        Some(first_fetch),
        "a failure does not pretend the data is newer"
    );
    assert!(
        stale.providers[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("catalog offline"))
    );

    provider.fail_refresh(false);
    let report = registry.refresh(Some("alpha")).await.expect("refresh runs");
    assert!(report.is_ok());
    let fresh = registry.snapshot();
    assert_eq!(fresh.providers[0].status, CatalogStatus::Ready);
    assert_eq!(fresh.models()[0].id.model, "two");
    assert!(fresh.providers[0].error.is_none());
}

#[tokio::test]
async fn one_unavailable_provider_does_not_hide_another() {
    let registry = ProviderRegistry::new();
    let broken = TestProvider::new("broken", vec![model("broken", "never")]);
    broken.fail_refresh(true);
    let healthy = TestProvider::new("healthy", vec![model("healthy", "works")]);
    registry.register(broken).expect("registers");
    registry.register(healthy).expect("registers");

    let catalog = registry.catalog().await;
    let broken_entry = catalog.provider("broken").expect("reported");
    assert_eq!(broken_entry.status, CatalogStatus::Unavailable);
    assert!(broken_entry.models.is_empty());
    assert!(broken_entry.error.is_some());
    assert_eq!(
        catalog.by_provider("healthy").len(),
        1,
        "the healthy provider still publishes"
    );
}

#[tokio::test]
async fn a_provider_added_or_removed_is_reflected_immediately() {
    let registry = ProviderRegistry::new();
    assert!(registry.catalog().await.is_empty());

    let provider = TestProvider::new("alpha", vec![model("alpha", "one")]);
    registry.register(provider).expect("registers");
    assert_eq!(registry.catalog().await.len(), 1);

    registry.unregister("alpha");
    let catalog = registry.catalog().await;
    assert!(catalog.is_empty());
    assert!(catalog.provider("alpha").is_none());
    assert!(registry.models().await.is_empty());
}

#[tokio::test]
async fn refresh_defaults_to_discovery_for_a_provider_without_a_live_source() {
    let registry = ProviderRegistry::new();
    let mut provider = TestProvider::new("alpha", vec![model("alpha", "one")]);
    Arc::get_mut(&mut provider)
        .expect("sole owner")
        .override_refresh = false;
    registry.register(provider.clone()).expect("registers");

    registry.catalog().await;
    assert_eq!(provider.discovers(), 1);
    registry.refresh(None).await.expect("refresh");
    assert_eq!(
        provider.discovers(),
        2,
        "the default refresh rediscovers through discover_models"
    );
    assert_eq!(provider.refreshes(), 0, "the overridden body was not used");
}

#[tokio::test]
async fn unknown_provider_and_provider_metadata_are_reported() {
    let registry = ProviderRegistry::new();
    let provider = TestProvider::new("alpha", vec![model("alpha", "one")]);
    registry.register(provider).expect("registers");
    let error = registry
        .refresh(Some("ghost"))
        .await
        .expect_err("unknown provider");
    assert!(matches!(error, harness_core::api::HarnessError::NoProvider(id) if id == "ghost"));
    assert_eq!(registry.metadata().len(), 1);
    assert_eq!(registry.metadata()[0].display_name, "ALPHA");
}

#[tokio::test]
async fn the_snapshot_serializes_for_any_frontend() {
    let mut provider_metadata_model = model("alpha", "rich");
    provider_metadata_model.provider_metadata = Some(json!({"raw_field": {"nested": true}}));
    provider_metadata_model.pricing = Some(ModelPricing {
        input: Some(1.5),
        output: Some(2.5),
        ..ModelPricing::default()
    });
    provider_metadata_model.cost_class = CostClass::Priced;
    let provider = TestProvider::new("alpha", vec![provider_metadata_model]);
    let registry = ProviderRegistry::new();
    registry.register(provider).expect("registers");
    let catalog = registry.catalog().await;

    let value = serde_json::to_value(&catalog).expect("serializes");
    assert_eq!(value["providers"][0]["provider"]["id"], "alpha");
    assert_eq!(value["providers"][0]["status"], "ready");
    assert_eq!(
        value["providers"][0]["models"][0]["pricing"]["currency"],
        "USD"
    );
    assert_eq!(
        value["providers"][0]["models"][0]["pricing"]["unit"],
        "per_million_tokens"
    );
    assert_eq!(value["providers"][0]["models"][0]["pricing"]["input"], 1.5);
    assert!(
        value["providers"][0]["models"][0]["pricing"]
            .get("output")
            .is_some()
    );
    assert_eq!(
        value["providers"][0]["models"][0]["provider_metadata"]["raw_field"]["nested"],
        true
    );

    let back: harness_core::api::ModelCatalog = serde_json::from_value(value).expect("round-trips");
    assert_eq!(back.len(), 1);
    assert_eq!(
        back.models()[0].provider_metadata,
        Some(json!({"raw_field": {"nested": true}}))
    );
}

/// An extension that only registers one provider, for the harness-level tests.
struct ProviderExtension {
    provider: Arc<dyn Provider>,
}

#[async_trait]
impl HarnessExtension for ProviderExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("test-provider", "Test Provider", "1", "catalog fixture")
            .with_capability(CapabilityKind::Provider)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_provider(self.provider.clone())
    }
}

#[tokio::test]
async fn the_frontend_api_exposes_and_refreshes_the_catalog() {
    let provider = TestProvider::new("alpha", vec![model("alpha", "one")]);
    let extension = Arc::new(ProviderExtension {
        provider: provider.clone(),
    });
    let harness = Harness::builder(HarnessConfig {
        working_dir: Some(std::env::temp_dir()),
        ..HarnessConfig::default()
    })
    .extension(extension)
    .build()
    .await
    .expect("builds");

    let catalog = harness.model_catalog();
    assert_eq!(catalog.len(), 1, "loaded during build");
    assert!(catalog.find_by_id("alpha/one").is_some());

    let handle = harness.handle();
    assert_eq!(handle.model_catalog().len(), 1);

    provider.set_models(vec![model("alpha", "two")]);
    let report = handle
        .refresh_model_catalog(Some("alpha".into()))
        .await
        .expect("refresh");
    assert!(report.is_ok());
    assert!(handle.model_catalog().find_by_id("alpha/two").is_some());

    let all = harness
        .refresh_model_catalog(None)
        .await
        .expect("refresh all");
    assert_eq!(all.providers.len(), 1);

    let unknown = handle
        .refresh_model_catalog(Some("ghost".into()))
        .await
        .expect_err("unknown provider");
    assert!(matches!(
        unknown,
        harness_core::api::HarnessError::NoProvider(id) if id == "ghost"
    ));

    harness.shutdown().await;
}
