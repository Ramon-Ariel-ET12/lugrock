//! Provider credentials through the public contract: `/login`, `/logout`, the
//! store, and the adoption a restart performs.
//!
//! The provider here is a plain `Provider` implementation, the frontend is a
//! plain `Frontend`, and the store is a plain `CredentialStore` — which is the
//! point: signing in is contract, not terminal code.

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::api::{
    AgentEvent, AuthMethod, AuthMethodKind, CommandApi, CompletionRequest, Credential,
    CredentialStore, Frontend, FrontendApi, FrontendError, FrontendManifest, HarnessError,
    HarnessEvent, HarnessExtension, InteractionAnswer, InteractionEvent, InteractionEventKind,
    InteractionKind, InteractionOrigin, InteractionRequest, InteractionResponse, ModelId,
    ModelInfo, PendingInteraction, Provider, ProviderError, ProviderMetadata, ProviderStream,
    TextSpec,
};
use harness_core::{Harness, HarnessBuilder, HarnessConfig};
use tokio_util::sync::CancellationToken;

// --------------------------------------------------------------- provider

/// Records what the runtime handed it and what it was asked to verify.
#[derive(Default)]
struct AuthProvider {
    adopted: Mutex<Vec<Credential>>,
    verified: Mutex<Vec<String>>,
    /// Reject a credential whose secret is this value.
    reject: Option<&'static str>,
    /// Declare no method at all, for the "environment only" case.
    methods: bool,
}

impl AuthProvider {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            methods: true,
            ..Self::default()
        })
    }

    fn adopted(&self) -> Vec<Credential> {
        self.adopted.lock().expect("adopted").clone()
    }
}

struct AuthProviderExtension {
    provider: Arc<AuthProvider>,
}

#[async_trait]
impl HarnessExtension for AuthProviderExtension {
    fn manifest(&self) -> harness_core::api::ExtensionManifest {
        harness_core::api::ExtensionManifest::new("auth-provider", "Auth Provider", "0.1.0", "test")
            .with_capability(harness_core::api::CapabilityKind::Provider)
    }

    async fn initialize(
        &self,
        context: &harness_core::api::ExtensionContext,
    ) -> Result<(), harness_core::api::ExtensionError> {
        context.register_provider(self.provider.clone())
    }
}

#[async_trait]
impl Provider for AuthProvider {
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            id: harness_core::api::ProviderId::new("auth"),
            display_name: "Auth Provider".to_string(),
            version: "0.1.0".to_string(),
        }
    }

    async fn discover_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![support::model("main")])
    }

    fn default_model(&self) -> Option<ModelId> {
        Some(ModelId::new("mock", "main"))
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::Other("not used".to_string()))
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        if !self.methods {
            return Vec::new();
        }
        vec![
            AuthMethod::new(
                "paste",
                "Paste a token",
                AuthMethodKind::ApiKey,
                |interaction| {
                    Box::pin(async move {
                        let request = InteractionRequest::text(
                            InteractionOrigin::new("/login"),
                            "token",
                            TextSpec::new("token").secret(),
                        );
                        let outcome = interaction.ask(request).await?;
                        let Some(InteractionAnswer::Text { value }) = outcome.answer() else {
                            return Err(HarnessError::Message("cancelled".to_string()));
                        };
                        Ok(Credential::new(
                            harness_core::api::ProviderId::new("auth"),
                            "paste",
                            value.clone(),
                        ))
                    })
                },
            ),
            AuthMethod::new("broken", "Always fails", AuthMethodKind::External, |_| {
                Box::pin(async {
                    Err(HarnessError::Message(
                        "the flow could not start".to_string(),
                    ))
                })
            }),
        ]
    }

    fn set_credential(&self, credential: Credential) {
        self.adopted.lock().expect("adopted").push(credential);
    }

    fn readiness(&self) -> Option<String> {
        None
    }

    async fn verify_credential(&self, credential: &Credential) -> Result<(), String> {
        self.verified
            .lock()
            .expect("verified")
            .push(credential.secret.clone());
        match self.reject {
            Some(rejected) if credential.secret == rejected => {
                Err("the key was rejected: authentication failed".to_string())
            }
            _ => Ok(()),
        }
    }
}

// ------------------------------------------------------------------ store

#[derive(Default)]
struct MemoryStore {
    entries: Mutex<Vec<Credential>>,
}

#[async_trait]
impl CredentialStore for MemoryStore {
    async fn read(&self, provider: &harness_core::api::ProviderId) -> Option<Credential> {
        self.entries
            .lock()
            .expect("entries")
            .iter()
            .find(|credential| credential.provider == *provider)
            .cloned()
    }

    async fn write(&self, credential: Credential) -> Result<(), String> {
        let mut entries = self.entries.lock().expect("entries");
        entries.retain(|existing| existing.provider != credential.provider);
        entries.push(credential);
        Ok(())
    }

    async fn delete(&self, provider: &harness_core::api::ProviderId) -> Result<(), String> {
        self.entries
            .lock()
            .expect("entries")
            .retain(|credential| credential.provider != *provider);
        Ok(())
    }
}

// --------------------------------------------------------------- frontend

/// Answers every request with one scripted answer and records what it saw.
struct ScriptedFrontend {
    answer: InteractionAnswer,
    seen: Arc<Mutex<Vec<PendingInteraction>>>,
}

#[async_trait]
impl Frontend for ScriptedFrontend {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest {
            id: "scripted".to_string(),
            name: "scripted".to_string(),
            interactions: InteractionKind::all().to_vec(),
        }
    }

    async fn run(
        &self,
        api: Arc<dyn FrontendApi>,
        cancel: CancellationToken,
    ) -> Result<(), FrontendError> {
        let mut subscription = api.subscribe_with_replay();
        loop {
            let envelope = tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                envelope = subscription.recv() => envelope,
            };
            let Some(envelope) = envelope else {
                return Ok(());
            };
            let HarnessEvent::Interaction(InteractionEvent { kind, pending, .. }) = envelope.event
            else {
                continue;
            };
            if kind == InteractionEventKind::Requested {
                self.seen
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(pending.clone());
                let response = InteractionResponse::new(pending.id.clone(), self.answer.clone());
                let _ = api.respond_interaction(response).await;
            }
        }
    }
}

struct ScriptedFrontendExtension {
    frontend: Arc<ScriptedFrontend>,
}

#[async_trait]
impl HarnessExtension for ScriptedFrontendExtension {
    fn manifest(&self) -> harness_core::api::ExtensionManifest {
        harness_core::api::ExtensionManifest::new("scripted", "scripted", "0.1.0", "test frontend")
            .with_capability(harness_core::api::CapabilityKind::Frontend)
    }

    async fn initialize(
        &self,
        context: &harness_core::api::ExtensionContext,
    ) -> Result<(), harness_core::api::ExtensionError> {
        context.register_frontend(self.frontend.clone())
    }
}

// ----------------------------------------------------------------- helpers

async fn build(
    provider: &Arc<AuthProvider>,
    store: &Arc<MemoryStore>,
    answer: Option<InteractionAnswer>,
) -> (Harness, Arc<Mutex<Vec<PendingInteraction>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let has_frontend = answer.is_some();
    let mut builder: HarnessBuilder = Harness::builder(HarnessConfig {
        system_prompt: "test".to_string(),
        credential_store: Some(store.clone()),
        ..HarnessConfig::default()
    })
    .extension(Arc::new(AuthProviderExtension {
        provider: provider.clone(),
    }));
    if let Some(answer) = answer {
        builder = builder.extension(Arc::new(ScriptedFrontendExtension {
            frontend: Arc::new(ScriptedFrontend {
                answer,
                seen: seen.clone(),
            }),
        }));
    }
    let harness = builder.build().await.expect("the harness builds");
    // Only a harness with a frontend needs its loop running; without one there
    // is nothing to serve and no dialog can be answered.
    if has_frontend {
        let running = harness.clone();
        tokio::spawn(async move {
            let _ = running.run().await;
        });
        // The frontend subscribes at the start of `run`; giving it a moment is
        // cheaper than a retry loop around every assertion.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    (harness, seen)
}

fn provider_id() -> harness_core::api::ProviderId {
    harness_core::api::ProviderId::new("auth")
}

// ------------------------------------------------------------------- tests

#[tokio::test]
async fn a_login_runs_the_provider_flow_and_stores_what_it_returns() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    let (harness, seen) = build(
        &provider,
        &store,
        Some(InteractionAnswer::text("sk-from-the-user")),
    )
    .await;

    let report = harness
        .handle()
        .log_in(&provider_id(), "paste")
        .await
        .expect("the login succeeds");
    assert_eq!(report.provider, provider_id());
    assert_eq!(report.method, "paste");
    assert!(
        report.summary.contains("Auth Provider"),
        "the summary names the provider: {}",
        report.summary
    );
    assert!(
        !report.summary.contains("sk-from-the-user"),
        "the summary must not echo the secret"
    );

    let stored = store
        .read(&provider_id())
        .await
        .expect("the credential is stored");
    assert_eq!(stored.secret, "sk-from-the-user");
    assert_eq!(
        provider
            .adopted()
            .last()
            .map(|credential| credential.secret.as_str()),
        Some("sk-from-the-user"),
        "the live provider adopts the new credential"
    );
    let asked = {
        let seen = seen.lock().expect("seen");
        assert_eq!(seen.len(), 1, "one dialog was asked for");
        seen[0].request.kind()
    };
    assert_eq!(
        asked,
        InteractionKind::Text,
        "the provider asked for a text value"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_credential_the_provider_rejects_is_not_stored() {
    let mut provider = AuthProvider {
        reject: Some("bad-key"),
        ..AuthProvider::default()
    };
    provider.methods = true;
    let provider = Arc::new(provider);
    let store = Arc::new(MemoryStore::default());
    let (harness, _) = build(&provider, &store, Some(InteractionAnswer::text("bad-key"))).await;

    let error = harness
        .handle()
        .log_in(&provider_id(), "paste")
        .await
        .expect_err("a rejected key fails the login");
    assert!(error.to_string().contains("rejected"), "got: {error}");
    assert!(
        store.read(&provider_id()).await.is_none(),
        "nothing is stored when verification fails"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn an_unknown_method_is_refused_with_the_ones_that_exist() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    let (harness, _) = build(&provider, &store, None).await;
    let error = harness
        .handle()
        .log_in(&provider_id(), "carrier-pigeon")
        .await
        .expect_err("no such method");
    assert!(error.to_string().contains("carrier-pigeon"), "got: {error}");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_profile_that_declares_no_method_says_so_instead_of_failing_obscurely() {
    let provider = Arc::new(AuthProvider {
        methods: false,
        ..AuthProvider::default()
    });
    let store = Arc::new(MemoryStore::default());
    let (harness, _) = build(&provider, &store, None).await;
    let error = harness
        .handle()
        .log_in(&provider_id(), "paste")
        .await
        .expect_err("nothing to call");
    assert!(
        error.to_string().contains("environment"),
        "the message names the alternative: {error}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_failing_flow_reports_its_own_message() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    let (harness, _) = build(&provider, &store, None).await;
    let error = harness
        .handle()
        .log_in(&provider_id(), "broken")
        .await
        .expect_err("the flow fails");
    assert!(
        error.to_string().contains("could not start"),
        "the provider's message survives: {error}"
    );
    harness.shutdown().await;
}

#[tokio::test]
async fn a_stored_credential_is_adopted_before_the_first_request() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    store
        .write(Credential::new(provider_id(), "paste", "stored-key"))
        .await
        .expect("seed the store");
    let (harness, _) = build(&provider, &store, None).await;
    let adopted = provider.adopted();
    assert_eq!(adopted.len(), 1, "the provider was given its credential");
    assert_eq!(adopted[0].secret, "stored-key");
    harness.shutdown().await;
}

#[tokio::test]
async fn a_reload_hands_the_stored_credential_to_the_fresh_provider_again() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    store
        .write(Credential::new(provider_id(), "paste", "stored-key"))
        .await
        .expect("seed the store");
    let (harness, _) = build(&provider, &store, None).await;
    assert_eq!(provider.adopted().len(), 1);
    harness
        .reload_extensions()
        .await
        .expect("the reload succeeds");
    let adopted = provider.adopted();
    assert_eq!(
        adopted.len(),
        2,
        "a reloaded provider is handed the credential again"
    );
    assert_eq!(adopted[1].secret, "stored-key");
    harness.shutdown().await;
}

#[tokio::test]
async fn logging_out_forgets_the_stored_credential() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    store
        .write(Credential::new(provider_id(), "paste", "stored-key"))
        .await
        .expect("seed the store");
    let (harness, _) = build(&provider, &store, None).await;
    harness
        .handle()
        .log_out(&provider_id())
        .await
        .expect("the logout succeeds");
    assert!(store.read(&provider_id()).await.is_none());
    harness.shutdown().await;
}

#[tokio::test]
async fn a_login_without_a_store_is_refused_rather_than_silently_dropped() {
    let provider = AuthProvider::new();
    let harness = Harness::builder(HarnessConfig {
        system_prompt: "test".to_string(),
        ..HarnessConfig::default()
    })
    .extension(Arc::new(AuthProviderExtension {
        provider: provider.clone(),
    }))
    .build()
    .await
    .expect("the harness builds");
    let error = harness
        .handle()
        .log_in(&provider_id(), "paste")
        .await
        .expect_err("there is nowhere to store it");
    assert!(
        error.to_string().contains("credential store"),
        "got: {error}"
    );
    harness.shutdown().await;
}

/// A frontend that is not attached is what the API reports, not a hang.
#[tokio::test]
async fn a_login_with_no_frontend_reports_that_no_dialog_can_be_shown() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    let (harness, _) = build(&provider, &store, None).await;
    let error = harness
        .handle()
        .log_in(&provider_id(), "paste")
        .await
        .expect_err("no frontend can present the prompt");
    assert!(
        error.to_string().to_lowercase().contains("frontend"),
        "got: {error}"
    );
    harness.shutdown().await;
}

/// The runtime never puts a credential into the transcript, which is what a
/// model would then read back.
#[tokio::test]
async fn a_login_emits_no_transcript_message() {
    let provider = AuthProvider::new();
    let store = Arc::new(MemoryStore::default());
    let (harness, _) = build(
        &provider,
        &store,
        Some(InteractionAnswer::text("sk-secret")),
    )
    .await;
    let mut events = harness.subscribe_with_replay();
    harness
        .handle()
        .log_in(&provider_id(), "paste")
        .await
        .expect("the login succeeds");
    while let Some(envelope) = events.try_recv() {
        if let HarnessEvent::Agent(AgentEvent::MessageStart { message }) = &envelope.event {
            assert!(
                !format!("{message:?}").contains("sk-secret"),
                "a credential reached the transcript: {message:?}"
            );
        }
    }
    harness.shutdown().await;
}
