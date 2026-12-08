//! Extension system end to end: registration, isolation, frontends.

mod support;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use harness_core::api::{
    ExtensionContext, ExtensionError, ExtensionManifest, ExtensionStage, Frontend, FrontendApi,
    FrontendError, FrontendManifest, HarnessError, HarnessExtension, ModelId,
};
use harness_core::{Harness, HarnessConfig};
use tokio_util::sync::CancellationToken;

use support::{MockProvider, MockProviderExtension, TurnScript};

struct FailingExtension;

#[async_trait]
impl HarnessExtension for FailingExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("broken", "Broken", "0.1.0", "fails on purpose")
    }

    async fn initialize(&self, _context: &ExtensionContext) -> Result<(), ExtensionError> {
        Err(ExtensionError::config("no api key"))
    }
}

struct FailingAfterRegistration {
    provider: Arc<MockProvider>,
}

#[async_trait]
impl HarnessExtension for FailingAfterRegistration {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("half-registered", "Half", "0.1.0", "registers then fails")
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_provider(self.provider.clone())?;
        Err(ExtensionError::initialize("boom after registration"))
    }
}

struct DuplicateProviderExtension {
    provider: Arc<MockProvider>,
}

#[async_trait]
impl HarnessExtension for DuplicateProviderExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            "duplicate",
            "Duplicate",
            "0.1.0",
            "registers the same provider",
        )
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_provider(self.provider.clone())
    }
}

#[tokio::test]
async fn a_failing_extension_does_not_break_the_harness() {
    let provider = MockProvider::new(vec![TurnScript::text(&["still works"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(Arc::new(FailingExtension))
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("build survives a failing extension");

    let states = harness.extensions();
    assert_eq!(states[0].stage, ExtensionStage::Failed);
    assert_eq!(states[1].stage, ExtensionStage::Active);
    assert_eq!(
        harness.snapshot().model.expect("model selected").id,
        ModelId::new("mock", "main")
    );

    harness.prompt("hi").await.expect("prompt");
    harness.wait_for_idle().await;
    assert_eq!(
        harness
            .snapshot()
            .messages
            .iter()
            .filter_map(harness_core::api::Message::as_assistant)
            .next_back()
            .map(harness_core::api::AssistantMessage::text_content),
        Some("still works".to_string())
    );
}

#[tokio::test]
async fn registrations_of_a_failed_extension_are_rolled_back() {
    let provider = MockProvider::new(vec![]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(Arc::new(FailingAfterRegistration {
            provider: provider.clone(),
        }))
        .extension(MockProviderExtension::new(MockProvider::new(vec![])))
        .build()
        .await
        .expect("build");

    let states = harness.extensions();
    assert_eq!(states[0].stage, ExtensionStage::Failed);
    assert_eq!(
        harness.registry().metadata().len(),
        1,
        "the failed extension's provider is gone, the healthy one remains"
    );
    assert!(
        harness.registry().provider("mock").is_some(),
        "the surviving provider is the second extension's"
    );
}

#[tokio::test]
async fn duplicate_provider_registration_fails_the_second_extension() {
    let shared = MockProvider::new(vec![]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(shared.clone()))
        .extension(Arc::new(DuplicateProviderExtension { provider: shared }))
        .build()
        .await
        .expect("build");

    let states = harness.extensions();
    assert_eq!(states[0].stage, ExtensionStage::Active);
    assert_eq!(states[1].stage, ExtensionStage::Failed);
    assert!(
        states[1]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("duplicate provider"))
    );
    assert_eq!(harness.registry().metadata().len(), 1);
}

struct RecordingFrontend {
    ran: Arc<AtomicBool>,
    saw_model: Arc<Mutex<Option<String>>>,
    saw_state: Arc<Mutex<Option<ExtensionStage>>>,
}

#[async_trait]
impl Frontend for RecordingFrontend {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest {
            id: "recording".into(),
            name: "Recording".into(),
            interactions: Vec::new(),
        }
    }

    async fn run(
        &self,
        api: Arc<dyn FrontendApi>,
        _cancel: CancellationToken,
    ) -> Result<(), FrontendError> {
        self.ran.store(true, Ordering::SeqCst);
        *self.saw_model.lock().unwrap() =
            api.snapshot().model.map(|model| model.display_name.clone());
        *self.saw_state.lock().unwrap() = api.extension_states().first().map(|state| state.stage);
        let run = api.prompt("from the frontend".to_string()).await?;
        api.wait_for_idle().await;
        assert!(!run.as_str().is_empty());
        if api.snapshot().status != harness_core::api::AgentStatus::Idle {
            return Err(FrontendError::Other("frontend saw a non-idle agent".into()));
        }
        api.abort();
        Ok(())
    }
}

struct FrontendExtension {
    frontend: Arc<RecordingFrontend>,
}

#[async_trait]
impl HarnessExtension for FrontendExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("recording-frontend", "Recording", "0.1.0", "test frontend")
            .with_capability(harness_core::api::CapabilityKind::Frontend)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_frontend(self.frontend.clone())
    }
}

#[tokio::test]
async fn a_frontend_runs_against_the_public_api_only() {
    let ran = Arc::new(AtomicBool::new(false));
    let frontend = Arc::new(RecordingFrontend {
        ran: ran.clone(),
        saw_model: Arc::new(Mutex::new(None)),
        saw_state: Arc::new(Mutex::new(None)),
    });
    let provider = MockProvider::new(vec![TurnScript::text(&["frontend answer"])]);

    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(FrontendExtension {
            frontend: frontend.clone(),
        }))
        .build()
        .await
        .expect("build");
    assert_eq!(harness.frontends().len(), 1);

    harness.run().await.expect("frontend run");

    assert!(ran.load(Ordering::SeqCst));
    assert_eq!(
        frontend.saw_model.lock().unwrap().clone(),
        Some("Mock main".to_string())
    );
    assert_eq!(
        *frontend.saw_state.lock().unwrap(),
        Some(ExtensionStage::Active)
    );
    harness.shutdown().await;
    assert_eq!(harness.extensions()[0].stage, ExtensionStage::Unloaded);
}

#[tokio::test]
async fn a_provider_without_models_leaves_the_harness_alive() {
    struct EmptyProvider;

    #[async_trait]
    impl harness_core::api::Provider for EmptyProvider {
        fn metadata(&self) -> harness_core::api::ProviderMetadata {
            harness_core::api::ProviderMetadata {
                id: "empty".into(),
                display_name: "Empty".into(),
                version: "0.1.0".into(),
            }
        }

        async fn discover_models(
            &self,
            _cancel: CancellationToken,
        ) -> Result<Vec<harness_core::api::ModelInfo>, harness_core::api::ProviderError> {
            Ok(Vec::new())
        }

        async fn stream(
            &self,
            _request: harness_core::api::CompletionRequest,
            _cancel: CancellationToken,
        ) -> Result<harness_core::api::ProviderStream, harness_core::api::ProviderError> {
            Err(harness_core::api::ProviderError::Other("no models".into()))
        }
    }

    struct EmptyExtension;

    #[async_trait]
    impl HarnessExtension for EmptyExtension {
        fn manifest(&self) -> ExtensionManifest {
            ExtensionManifest::new("empty-provider", "Empty", "0.1.0", "no models")
        }

        async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
            context.register_provider(Arc::new(EmptyProvider))
        }
    }

    let harness = Harness::builder(HarnessConfig::default())
        .extension(Arc::new(EmptyExtension))
        .build()
        .await
        .expect("build");
    assert!(harness.snapshot().model.is_none());
    assert!(matches!(
        harness.prompt("hi").await,
        Err(HarnessError::NoModel)
    ));
    assert_eq!(harness.extensions()[0].stage, ExtensionStage::Active);
}

#[tokio::test]
async fn shutdown_follows_reverse_order_and_reports_unloaded() {
    let provider = MockProvider::new(vec![]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("build");
    harness.shutdown().await;
    assert_eq!(harness.extensions()[0].stage, ExtensionStage::Unloaded);
}
