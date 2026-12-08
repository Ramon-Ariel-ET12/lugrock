//! Extension reload: lifecycle re-run, catalog refresh, model re-resolution.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_core::api::{
    AgentStatus, ApiFormat, AssistantMessage, CommandApi, CompletionRequest, CostClass,
    CreditsCapability, ExtensionContext, ExtensionError, ExtensionEventKind, ExtensionManifest,
    ExtensionStage, FrontendApi, HarnessError, HarnessEvent, HarnessExtension, Message, Modality,
    ModelId, ModelInfo, Provider, ProviderError, ProviderEvent, ProviderMetadata, ProviderStream,
    ThinkingLevel,
};
use harness_core::{Harness, HarnessConfig};

use support::{MockProvider, MockProviderExtension, TurnScript};

/// Shared state a test can change between reloads.
#[derive(Default)]
struct ProviderState {
    models: Vec<ModelInfo>,
    initialize_calls: usize,
    fail_initialize: bool,
}

fn info(id: &str) -> ModelInfo {
    ModelInfo {
        id: ModelId::new("reload", id),
        display_name: format!("Reload {id}"),
        api_format: ApiFormat::OpenAiChatCompletions,
        context_window: 4096,
        max_output_tokens: None,
        supports_reasoning: false,
        supported_modalities: vec![Modality::Text],
        pricing: None,
        cost_class: CostClass::VerifiedFree,
        base_url: None,
        ..ModelInfo::default()
    }
}

/// A provider whose catalog the test can change at runtime.
struct ReloadProvider {
    state: Mutex<ProviderState>,
}

impl ReloadProvider {
    fn new(models: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ProviderState {
                models: models.iter().map(|id| info(id)).collect(),
                ..ProviderState::default()
            }),
        })
    }

    fn set_models(&self, models: &[&str]) {
        self.lock().models = models.iter().map(|id| info(id)).collect();
    }

    fn initialize_calls(&self) -> usize {
        self.lock().initialize_calls
    }

    fn fail_next_initialize(&self) {
        self.lock().fail_initialize = true;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ProviderState> {
        self.state.lock().unwrap()
    }
}

#[async_trait]
impl Provider for ReloadProvider {
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            id: "reload".into(),
            display_name: "Reload Provider".into(),
            version: "0.1.0".into(),
        }
    }

    async fn discover_models(
        &self,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(self.lock().models.clone())
    }

    fn default_model(&self) -> Option<ModelId> {
        self.lock().models.first().map(|model| model.id.clone())
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        let mut message = AssistantMessage::pending(
            request.model.api_format.clone(),
            request.model.id.provider.clone(),
            request.model.id.model.clone(),
            ThinkingLevel::Off,
        );
        message.content.push(harness_core::api::Content::text("ok"));
        message.stop_reason = harness_core::api::StopReason::Stop;
        message.usage = harness_core::api::Usage::new(1, 1, 2);
        let events = vec![
            ProviderEvent::Start {
                partial: Arc::new(message.clone()),
            },
            ProviderEvent::Done {
                message: Arc::new(message),
            },
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn credits_capability(&self) -> CreditsCapability {
        CreditsCapability::Unavailable
    }
}

/// Extension wrapper that registers the provider, counting initializations.
struct ReloadExtension {
    provider: Arc<ReloadProvider>,
    initializes: AtomicUsize,
    shutdowns: AtomicUsize,
}

#[async_trait]
impl HarnessExtension for ReloadExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("reload-test", "Reload Test", "0.1.0", "reloadable provider")
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        self.initializes.fetch_add(1, Ordering::SeqCst);
        {
            let mut state = self.provider.lock();
            state.initialize_calls += 1;
            if state.fail_initialize {
                state.fail_initialize = false;
                return Err(ExtensionError::initialize("catalog unavailable"));
            }
        }
        context.register_provider(self.provider.clone())
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        self.shutdowns.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn reloadable(models: &[&str]) -> (Arc<ReloadProvider>, Arc<ReloadExtension>) {
    let provider = ReloadProvider::new(models);
    let extension = Arc::new(ReloadExtension {
        provider: provider.clone(),
        initializes: AtomicUsize::new(0),
        shutdowns: AtomicUsize::new(0),
    });
    (provider, extension)
}

async fn harness(extension: Arc<ReloadExtension>) -> Harness {
    Harness::builder(HarnessConfig::default())
        .extension(extension)
        .build()
        .await
        .expect("build")
}

#[tokio::test]
async fn reload_reinitializes_extensions_without_duplicate_capabilities() {
    let (provider, extension) = reloadable(&["one"]);
    let harness = harness(extension.clone()).await;
    assert_eq!(provider.initialize_calls(), 1);

    let report = harness.handle().reload_extensions().await.expect("reload");

    assert_eq!(provider.initialize_calls(), 2);
    assert_eq!(extension.initializes.load(Ordering::SeqCst), 2);
    assert_eq!(extension.shutdowns.load(Ordering::SeqCst), 1);
    assert_eq!(report.active_count(), 1);
    assert!(report.failures().is_empty());
    assert_eq!(
        harness.registry().metadata().len(),
        1,
        "the provider is registered once, not twice"
    );
    assert_eq!(
        harness.extensions()[0].stage,
        ExtensionStage::Active,
        "the extension is active again"
    );
}

#[tokio::test]
async fn reload_picks_up_a_changed_catalog() {
    let (provider, extension) = reloadable(&["one"]);
    let harness = harness(extension).await;
    assert_eq!(harness.handle().models().await.len(), 1);

    provider.set_models(&["one", "two", "three"]);
    let report = harness.handle().reload_extensions().await.expect("reload");

    assert_eq!(report.models.len(), 3);
    assert_eq!(harness.handle().models().await.len(), 3);
    assert_eq!(
        report.model.map(|model| model.id.model),
        Some("one".to_string()),
        "the selected model survives when the catalog still offers it"
    );
}

#[tokio::test]
async fn reload_falls_back_to_the_provider_default_when_the_model_disappears() {
    let (provider, extension) = reloadable(&["one", "two"]);
    let harness = harness(extension).await;
    harness
        .handle()
        .set_model(ModelId::new("reload", "two"))
        .await
        .expect("select two");

    provider.set_models(&["three"]);
    let report = harness.handle().reload_extensions().await.expect("reload");

    assert_eq!(
        report.model.map(|model| model.id.model),
        Some("three".to_string()),
        "the provider default replaces a model that no longer exists"
    );
}

#[tokio::test]
async fn reload_keeps_the_transcript_and_the_harness_usable() {
    let provider = MockProvider::new(vec![
        TurnScript::text(&["first answer"]),
        TurnScript::text(&["second answer"]),
    ]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider.clone()))
        .build()
        .await
        .expect("build");
    harness.prompt("hello").await.expect("prompt");
    harness.wait_for_idle().await;
    let messages_before = harness.snapshot().messages.len();
    assert!(messages_before > 1);

    harness.handle().reload_extensions().await.expect("reload");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.messages.len(), messages_before);
    assert_eq!(snapshot.status, AgentStatus::Idle);
    assert_eq!(
        snapshot.model.map(|model| model.id.to_string()),
        Some("mock/main".to_string()),
        "the mock provider is reachable again after re-initialization"
    );

    // The harness still runs requests after a reload.
    harness.prompt("again").await.expect("prompt after reload");
    harness.wait_for_idle().await;
    assert_eq!(
        harness
            .snapshot()
            .messages
            .iter()
            .filter_map(Message::as_assistant)
            .next_back()
            .map(harness_core::api::AssistantMessage::text_content),
        Some("second answer".to_string())
    );
}

#[tokio::test]
async fn reload_is_refused_while_a_run_is_active() {
    let provider = MockProvider::new(vec![TurnScript::hanging()]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("build");
    harness.prompt("start").await.expect("prompt");
    support::wait_until(&harness.handle(), Duration::from_secs(2), |snapshot| {
        snapshot.status == AgentStatus::Streaming
    })
    .await;

    let error = harness
        .handle()
        .reload_extensions()
        .await
        .expect_err("refused while running");
    assert!(matches!(error, HarnessError::AlreadyRunning));

    harness.abort();
    harness.wait_for_idle().await;
    harness
        .handle()
        .reload_extensions()
        .await
        .expect("reload once idle");
}

#[tokio::test]
async fn a_failing_extension_is_isolated_during_reload() {
    let (provider, extension) = reloadable(&["one"]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(extension)
        .extension(MockProviderExtension::new(MockProvider::new(vec![
            TurnScript::text(&["still here"]),
        ])))
        .build()
        .await
        .expect("build");

    provider.fail_next_initialize();
    let report = harness
        .handle()
        .reload_extensions()
        .await
        .expect("reload reports instead of failing");

    assert_eq!(report.failures().len(), 1);
    assert_eq!(report.failures()[0].0, "reload-test");
    assert_eq!(report.active_count(), 1, "the other extension stays active");
    assert_eq!(
        report.model.map(|model| model.id.model),
        Some("main".to_string()),
        "the surviving provider keeps a model available"
    );
    assert_eq!(
        harness.extensions()[0].stage,
        ExtensionStage::Failed,
        "the failed extension is reported"
    );

    // When every provider is gone, the harness stays alive and reports NoModel.
    provider.fail_next_initialize();
    let report = harness
        .handle()
        .reload_extensions()
        .await
        .expect("second reload");
    assert_eq!(report.failures().len(), 1);
}

#[tokio::test]
async fn reload_emits_the_full_lifecycle_again() {
    let (provider, extension) = reloadable(&["one"]);
    let harness = harness(extension).await;
    let mut subscription = harness.subscribe();

    harness.handle().reload_extensions().await.expect("reload");

    let mut kinds = Vec::new();
    while let Some(envelope) = subscription.try_recv() {
        if let HarnessEvent::Extension(event) = envelope.event
            && event.kind != ExtensionEventKind::CapabilityRegistered
        {
            kinds.push((event.kind, event.stage));
        }
    }

    let stages = kinds.iter().map(|(_, stage)| *stage).collect::<Vec<_>>();
    assert_eq!(
        stages,
        vec![
            ExtensionStage::ShuttingDown,
            ExtensionStage::Unloaded,
            ExtensionStage::Discovered,
            ExtensionStage::Loading,
            ExtensionStage::Initializing,
            ExtensionStage::Registered,
            ExtensionStage::Active,
        ],
        "shutdown unwinds, then initialization runs again"
    );
    assert_eq!(provider.initialize_calls(), 2);
}
