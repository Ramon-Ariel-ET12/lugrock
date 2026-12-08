//! The process host against a real extension binary.
//!
//! The fixture extension is a normal Rust program: it depends on `harness-sdk`
//! and the protocol crate, and it is compiled by this test. So what runs here is
//! exactly what a package author would ship — a separate executable that the
//! runtime starts, not a mock of one.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use harness_core::api::{
    AuthInteraction, Capability, Credential, ExtensionConfig, ExtensionContext, ExtensionError,
    ExtensionRegistrar, Frontend, HarnessError, HarnessExtension, InteractionAnswer,
    InteractionKind, InteractionOutcome, InteractionRequest, Provider, ProviderId,
};
use harness_core::extensions::Permission;
use harness_core::extensions::protocol::host::{HostError, ProcessExtension};
use tokio_util::sync::CancellationToken;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo-provider")
}

/// Builds the fixture once per test binary.
fn fixture() -> Option<PathBuf> {
    let available = std::process::Command::new("cargo")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("skipped: no cargo in PATH");
        return None;
    }
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("target")
        .join("fixture-sdk");
    let status = std::process::Command::new("cargo")
        .arg("build")
        .arg("--manifest-path")
        .arg(fixture_dir().join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .status()
        .expect("cargo runs");
    assert!(status.success(), "the fixture extension must build");
    let binary = target.join("debug").join("echo-provider");
    Some(binary)
}

#[derive(Default)]
struct Registrar {
    provider: Mutex<Option<Arc<dyn Provider>>>,
}

impl ExtensionRegistrar for Registrar {
    fn register_provider(&self, provider: Arc<dyn Provider>) -> Result<(), ExtensionError> {
        *self.provider.lock().unwrap() = Some(provider);
        Ok(())
    }

    fn register_frontend(&self, _frontend: Arc<dyn Frontend>) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration("no".to_string()))
    }

    fn register_capability(&self, _capability: Capability) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration("no".to_string()))
    }
}

impl Registrar {
    fn provider(&self) -> Arc<dyn Provider> {
        self.provider
            .lock()
            .unwrap()
            .clone()
            .expect("a provider was registered")
    }
}

fn permissions() -> Vec<Permission> {
    vec![
        Permission::Network,
        Permission::Credentials,
        Permission::Interactions,
    ]
}

async fn started(binary: &Path, id: &str) -> ProcessExtension {
    ProcessExtension::start(binary, id, ExtensionConfig::default(), None, permissions())
        .await
        .expect("the extension starts")
}

async fn registered(binary: &Path) -> Arc<dyn Provider> {
    let extension = started(binary, "echo-provider").await;
    let registrar = Arc::new(Registrar::default());
    let context = ExtensionContext::new(
        "echo-provider",
        ExtensionConfig::default(),
        CancellationToken::new(),
        registrar.clone(),
    );
    extension.initialize(&context).await.expect("it registers");
    registrar.provider()
}

#[tokio::test]
async fn a_started_package_registers_its_provider() {
    let Some(binary) = fixture() else { return };
    let extension = started(&binary, "echo-provider").await;
    assert_eq!(extension.provider_state().auth_methods.len(), 1);
    assert_eq!(
        extension
            .provider_state()
            .default_model
            .as_ref()
            .map(ToString::to_string),
        Some("echo-provider/echo".to_string())
    );
    extension.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_catalog_and_the_stream_come_from_the_process() {
    let Some(binary) = fixture() else { return };
    let provider = registered(&binary).await;
    let models = provider
        .discover_models(CancellationToken::new())
        .await
        .expect("a catalog");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id.to_string(), "echo-provider/echo");

    let request = harness_core::api::CompletionRequest {
        model: models[0].clone(),
        messages: Vec::new(),
        tools: Vec::new(),
        thinking_level: harness_core::api::ThinkingLevel::Off,
        max_output_tokens: None,
        session_id: None,
    };
    let mut stream = provider
        .stream(request, CancellationToken::new())
        .await
        .expect("a stream");
    let mut deltas = String::new();
    let mut done = false;
    while let Some(event) = stream.next().await {
        match event {
            harness_core::api::ProviderEvent::BlockDelta { delta, .. } => deltas.push_str(&delta),
            harness_core::api::ProviderEvent::Done { .. } => done = true,
            _ => {}
        }
    }
    assert_eq!(deltas, "hello world");
    assert!(done, "the stream ends with a done event");
}

#[tokio::test]
async fn a_rejected_credential_is_rejected_across_the_pipe() {
    let Some(binary) = fixture() else { return };
    let provider = registered(&binary).await;
    let bad = Credential::new(ProviderId::new("echo-provider"), "api-key", "bad");
    let error = provider.verify_credential(&bad).await.unwrap_err();
    assert!(error.contains("rejected"), "{error}");
    let good = Credential::new(ProviderId::new("echo-provider"), "api-key", "good");
    assert!(provider.verify_credential(&good).await.is_ok());
}

struct ScriptedAuth(&'static str);

#[async_trait::async_trait]
impl AuthInteraction for ScriptedAuth {
    async fn ask(&self, request: InteractionRequest) -> Result<InteractionOutcome, HarnessError> {
        assert_eq!(request.kind(), InteractionKind::Text);
        Ok(InteractionOutcome::responded(InteractionAnswer::Text {
            value: self.0.to_string(),
        }))
    }

    fn progress(&self, _message: &str) {}
}

#[tokio::test]
async fn a_sign_in_flow_asks_the_interface_through_the_host() {
    let Some(binary) = fixture() else { return };
    let provider = registered(&binary).await;
    let methods = provider.auth_methods();
    assert_eq!(methods.len(), 1);
    assert_eq!(methods[0].kind, harness_core::api::AuthMethodKind::ApiKey);
    let credential = (methods[0].login)(Arc::new(ScriptedAuth("sk-from-the-interface")))
        .await
        .expect("a credential");
    assert_eq!(credential.secret, "sk-from-the-interface");
    assert_eq!(credential.provider, ProviderId::new("echo-provider"));
    assert_eq!(credential.method, "api-key");
}

/// Builds the fixture behind a shell wrapper that passes `argument`.
///
/// The wrapper is a package too: the host starts a program, and what language or
/// wrapper it is has never mattered.
fn build_variant(argument: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let binary = fixture()?;
    let wrapper = std::env::temp_dir().join(format!(
        "echo-provider-wrapper-{}-{}",
        std::process::id(),
        argument.trim_start_matches('-')
    ));
    std::fs::write(
        &wrapper,
        format!("#!/bin/sh\nexec {} {argument}\n", binary.display()),
    )
    .ok()?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).ok()?;
    Some(wrapper)
}

#[tokio::test]
async fn a_package_built_against_another_contract_is_refused_with_both_versions() {
    let Some(wrapper) = build_variant("--api-version") else {
        return;
    };
    let error = ProcessExtension::start(
        &wrapper,
        "echo-provider",
        ExtensionConfig::default(),
        None,
        permissions(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, HostError::Incompatible { .. }), "{error}");
    let text = error.to_string();
    assert!(text.contains("`99`"), "{text}");
    assert!(text.contains(harness_core::api::API_VERSION), "{text}");
}

#[tokio::test]
async fn a_package_that_exits_before_introducing_itself_is_refused() {
    let Some(wrapper) = build_variant("--exit") else {
        return;
    };
    let error = ProcessExtension::start(
        &wrapper,
        "echo-provider",
        ExtensionConfig::default(),
        None,
        permissions(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, HostError::Handshake { .. }), "{error}");
    assert!(
        error.to_string().contains("without saying anything"),
        "{error}"
    );
}

#[tokio::test]
async fn a_package_that_announces_another_id_is_refused() {
    let Some(binary) = fixture() else { return };
    let error = ProcessExtension::start(
        &binary,
        "somebody-else",
        ExtensionConfig::default(),
        None,
        permissions(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, HostError::Handshake { .. }), "{error}");
    assert!(
        error.to_string().contains("somebody-else"),
        "the message names the directory: {error}"
    );
}

#[tokio::test]
async fn a_process_that_dies_mid_stream_owes_the_caller_a_terminal_error() {
    let Some(wrapper) = build_variant("--die-mid-stream") else {
        return;
    };
    let provider = registered(&wrapper).await;
    let model = provider
        .discover_models(CancellationToken::new())
        .await
        .expect("a catalog")
        .remove(0);
    let request = harness_core::api::CompletionRequest {
        model,
        messages: Vec::new(),
        tools: Vec::new(),
        thinking_level: harness_core::api::ThinkingLevel::Off,
        max_output_tokens: None,
        session_id: None,
    };
    let mut stream = provider
        .stream(request, CancellationToken::new())
        .await
        .expect("the stream starts");
    let mut saw_start = false;
    let mut terminal = None;
    while let Some(event) = stream.next().await {
        match event {
            harness_core::api::ProviderEvent::Start { .. } => saw_start = true,
            harness_core::api::ProviderEvent::Error { message } => {
                terminal = Some(message.error_message.clone());
                break;
            }
            harness_core::api::ProviderEvent::Done { .. } => {
                panic!("the process died before the stream ended");
            }
            _ => {}
        }
    }
    assert!(saw_start, "the first frame arrived before the process died");
    let message = terminal.expect("a stream that stops without a terminal event gets one");
    assert!(
        message
            .as_ref()
            .is_some_and(|message| message.contains("ended mid-stream")),
        "the error says the process ended: {message:?}"
    );
}

#[tokio::test]
async fn shutdown_stops_the_process() {
    let Some(binary) = fixture() else { return };
    let extension = started(&binary, "echo-provider").await;
    extension.shutdown().await.unwrap();
    // A second shutdown is harmless: the child is already gone.
    extension.shutdown().await.unwrap();
    assert!(!extension.is_running().await);
}

#[tokio::test]
async fn a_reload_starts_a_fresh_process_that_serves() {
    let Some(binary) = fixture() else { return };
    let extension = started(&binary, "echo-provider").await;
    let registrar = Arc::new(Registrar::default());
    let context = ExtensionContext::new(
        "echo-provider",
        ExtensionConfig::default(),
        CancellationToken::new(),
        registrar.clone(),
    );
    extension
        .initialize(&context)
        .await
        .expect("first initialize");
    extension.shutdown().await.unwrap();
    assert!(!extension.is_running().await, "shutdown ended the process");

    // `/reload` is shutdown followed by initialize on the same object.
    extension
        .initialize(&context)
        .await
        .expect("second initialize");
    assert!(extension.is_running().await);
    let models = registrar
        .provider()
        .discover_models(CancellationToken::new())
        .await
        .expect("the restarted process answers");
    assert_eq!(models.len(), 1);
    extension.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_rebuild_restarts_the_previous_binary() {
    let Some(binary) = fixture() else { return };
    let extension = started(&binary, "echo-provider")
        .await
        .with_refresh(|| Err("the rebuild failed".to_string()));
    let registrar = Arc::new(Registrar::default());
    let context = ExtensionContext::new(
        "echo-provider",
        ExtensionConfig::default(),
        CancellationToken::new(),
        registrar.clone(),
    );
    extension
        .initialize(&context)
        .await
        .expect("first initialize");
    extension.shutdown().await.unwrap();
    // The source plan fails, but the binary that already worked is still there:
    // a broken rebuild must not take the provider away.
    extension
        .initialize(&context)
        .await
        .expect("the previous build is reused");
    assert!(extension.is_running().await);
    extension.shutdown().await.unwrap();
}
