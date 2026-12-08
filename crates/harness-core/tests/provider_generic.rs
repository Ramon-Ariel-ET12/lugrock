//! The generic provider execution pipeline: a declarative profile drives catalog
//! loading, credential injection, request encoding, streaming, cost safety,
//! selection, cancellation and error classification.

use std::sync::Arc;

use futures::StreamExt;
use harness_core::api::{
    AccountCredits, ApiFormat, AuthMethod, CompletionRequest, CostClass, Credential,
    CreditsCapability, ModelId, ModelInfo, Provider, ProviderError, ProviderEvent,
    ProviderMetadata, ProviderStream, Support, ThinkingLevel,
};
use harness_core::providers::generic::{
    AuthSpec, CatalogEnvelope, CatalogParser, CatalogSpec, CostPolicy, GenericProvider, PastedKey,
    ProviderProfile, RouteDefinition, SelectionPolicy,
};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Debug, Deserialize)]
struct Raw {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
}

struct TestCatalog;

impl CatalogParser for TestCatalog {
    fn parse(&self, body: &str) -> Result<Vec<ModelInfo>, ProviderError> {
        let envelope: CatalogEnvelope<Raw> = serde_json::from_str(body)
            .map_err(|error| ProviderError::Protocol(format!("bad catalog: {error}")))?;
        let models = envelope
            .into_models()
            .into_iter()
            .map(|raw| {
                let cost_class = if raw.id.ends_with(":free") {
                    CostClass::VerifiedFree
                } else if raw.id.contains("paid") {
                    CostClass::Priced
                } else {
                    CostClass::Unknown
                };
                ModelInfo {
                    id: ModelId::new("test", &raw.id),
                    display_name: raw.name.unwrap_or_else(|| raw.id.clone()),
                    api_format: ApiFormat::OpenAiChatCompletions,
                    context_window: raw.context_length.unwrap_or(1000),
                    supported_protocols: vec![ApiFormat::OpenAiChatCompletions],
                    cost_class,
                    capabilities: harness_core::api::ModelCapabilities {
                        streaming: Support::Supported,
                        ..harness_core::api::ModelCapabilities::default()
                    },
                    ..ModelInfo::default()
                }
            })
            .collect();
        Ok(models)
    }
}

fn catalog(server: &MockServer) -> CatalogSpec {
    CatalogSpec::new(format!("{}/models", server.uri()), Arc::new(TestCatalog)).authenticated()
}

fn profile(server: &MockServer) -> ProviderProfile {
    ProviderProfile::new(
        ProviderMetadata {
            id: harness_core::api::ProviderId::new("test"),
            display_name: "Test Provider".to_string(),
            version: "1.0.0".to_string(),
        },
        catalog(server),
    )
    .with_route(RouteDefinition::new(
        ApiFormat::OpenAiChatCompletions,
        format!("{}/chat", server.uri()),
    ))
    .with_auth(AuthSpec::bearer(["TEST_API_KEY"]).with_secret("secret"))
    .with_cost(CostPolicy::strict().with_hint("Set TEST_PAID=1 to allow it."))
    .with_selection(SelectionPolicy::verified_free_only().with_preferred("free-model:free"))
}

fn request(model: ModelInfo) -> CompletionRequest {
    CompletionRequest {
        model,
        messages: vec![harness_core::api::Message::user_text("hi")],
        tools: Vec::new(),
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: Some(32),
        session_id: None,
    }
}

fn chat_stream() -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(
            "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
}

async fn collect(stream: ProviderStream) -> Vec<ProviderEvent> {
    stream.collect().await
}

fn done_text(events: &[ProviderEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            ProviderEvent::Done { message } => Some(message.clone()),
            _ => None,
        })
        .expect("a terminal Done event")
        .text_content()
}

fn model(models: &[ModelInfo], id: &str) -> ModelInfo {
    models
        .iter()
        .find(|model| model.id.model == id)
        .cloned()
        .expect("the catalog has the model")
}

#[tokio::test]
async fn a_profile_loads_the_catalog_selects_a_free_model_and_streams() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .and(header("authorization", "Bearer secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"id": "free-model:free", "name": "Free", "context_length": 2000,
                 "supported_endpoints": ["/chat/completions"]},
                {"id": "paid-model", "name": "Paid", "context_length": 4000,
                 "supported_endpoints": ["/chat/completions"]}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat"))
        .and(header("authorization", "Bearer secret"))
        .respond_with(chat_stream())
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    provider.preload().await.expect("the catalog loads");

    let models = provider.catalog();
    assert_eq!(models.len(), 2);
    assert_eq!(
        provider.default_model().map(|id| id.model),
        Some("free-model:free".to_string()),
        "the preferred verified-free model wins"
    );
    assert_eq!(
        provider.default_model().map(|id| id.model),
        Some("free-model:free".to_string()),
        "automatic selection never chooses a priced model"
    );

    let events = collect(
        provider
            .stream(
                request(model(&models, "free-model:free")),
                CancellationToken::new(),
            )
            .await
            .expect("the stream starts"),
    )
    .await;
    assert_eq!(done_text(&events), "OK");
}

#[tokio::test]
async fn the_engine_injects_the_credential_and_reports_its_absence() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "free-model:free", "supported_endpoints": ["/chat/completions"]}]
        })))
        .mount(&server)
        .await;

    let mut profile = profile(&server);
    profile.auth.initial_secret = None;
    profile.auth.env_vars = Vec::new();
    let provider = GenericProvider::new(profile);
    provider.preload().await.expect("the public catalog loads");
    assert!(!provider.is_signed_in());
    let readiness = provider.readiness().expect("a sign-in note");
    assert!(readiness.contains("/login"), "{readiness}");

    provider.set_credential(Credential::new(
        harness_core::api::ProviderId::new("test"),
        "api-key",
        "later-secret",
    ));
    assert!(provider.is_signed_in());
    assert_eq!(provider.readiness(), None);
}

#[tokio::test]
async fn an_invalid_key_is_a_typed_auth_error_not_an_availability_state() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "free-model:free", "supported_endpoints": ["/chat/completions"]}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat"))
        .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
            "error": {"code": "UNAUTHORIZED", "message": "Invalid 'Authorization' header or token."}
        })))
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    provider.preload().await.expect("catalog");
    let models = provider.catalog();
    let Err(error) = provider
        .stream(
            request(model(&models, "free-model:free")),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("a rejected key fails the request");
    };
    match error {
        ProviderError::Auth { message } => assert!(message.contains("Invalid")),
        other => panic!("expected Auth, got {other:?}"),
    }
}

#[tokio::test]
async fn priced_and_unknown_models_need_an_explicit_opt_in() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                {"id": "free-model:free", "supported_endpoints": ["/chat/completions"]},
                {"id": "paid-model", "supported_endpoints": ["/chat/completions"]},
                {"id": "mystery-model", "supported_endpoints": ["/chat/completions"]}
            ]
        })))
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    provider.preload().await.expect("catalog");
    let models = provider.catalog();
    for id in ["paid-model", "mystery-model"] {
        let Err(error) = provider
            .stream(request(model(&models, id)), CancellationToken::new())
            .await
        else {
            panic!("{id} must be refused without an opt-in");
        };
        let text = error.to_string();
        assert!(text.contains("TEST_PAID"), "{text}");
        assert!(
            text.contains("unknown") || text.contains("paid"),
            "the cost class is named: {text}"
        );
    }
}

#[tokio::test]
async fn an_unknown_model_is_refused_before_any_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "free-model:free", "supported_endpoints": ["/chat/completions"]}]
        })))
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    provider.preload().await.expect("catalog");
    let mut ghost = provider.catalog()[0].clone();
    ghost.id = ModelId::new("test", "ghost");
    let Err(error) = provider
        .stream(request(ghost), CancellationToken::new())
        .await
    else {
        panic!("an unknown model is refused");
    };
    assert!(matches!(
        error,
        ProviderError::UnsupportedModel { model, .. } if model == "ghost"
    ));
}

#[tokio::test]
async fn a_protocol_the_catalog_did_not_advertise_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "free-model:free", "supported_endpoints": ["/chat/completions"]}]
        })))
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    provider.preload().await.expect("catalog");
    let mut wrong = model(&provider.catalog(), "free-model:free");
    wrong.api_format = ApiFormat::OpenAiResponses;
    let Err(error) = provider
        .stream(request(wrong), CancellationToken::new())
        .await
    else {
        panic!("an unadvertised protocol is refused");
    };
    match error {
        ProviderError::UnsupportedModel { message, .. } => {
            assert!(message.contains("does not serve"), "{message}");
        }
        other => panic!("expected UnsupportedModel, got {other:?}"),
    }
}

#[tokio::test]
async fn cancellation_during_catalog_setup_returns_cancelled() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_secs(5))
                .set_body_json(serde_json::json!({"data": []})),
        )
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        token.cancel();
    });
    let Err(error) = provider.discover_models(cancel).await else {
        panic!("the delayed catalog must be cancelled");
    };
    assert!(matches!(error, ProviderError::Cancelled));
}

#[tokio::test]
async fn discovery_uses_the_loaded_snapshot_without_another_request() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "free-model:free", "supported_endpoints": ["/chat/completions"]}]
        })))
        .mount(&server)
        .await;

    let provider = GenericProvider::new(profile(&server));
    provider.preload().await.expect("catalog");
    let requests = server.received_requests().await.expect("recorded").len();
    let first = provider
        .discover_models(CancellationToken::new())
        .await
        .expect("cached");
    let second = provider
        .discover_models(CancellationToken::new())
        .await
        .expect("cached");
    assert_eq!(first.len(), second.len());
    assert_eq!(
        server.received_requests().await.expect("recorded").len(),
        requests,
        "discover does not re-fetch a loaded catalog"
    );
}

#[tokio::test]
async fn a_pinned_model_outside_the_catalog_is_a_startup_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{"id": "free-model:free", "supported_endpoints": ["/chat/completions"]}]
        })))
        .mount(&server)
        .await;

    let mut profile = profile(&server);
    profile.selection = profile.selection.clone().with_pinned("missing-model");
    let provider = GenericProvider::new(profile);
    let error = provider.preload().await.expect_err("the pin is validated");
    assert!(error.to_string().contains("missing-model"));
}

#[tokio::test]
async fn the_stock_api_key_method_is_offered_when_declared() {
    let server = MockServer::start().await;
    let mut profile = profile(&server);
    profile.auth.pasted_key = Some(PastedKey::new("Sign in with a key"));
    let provider = GenericProvider::new(profile);
    let methods: Vec<AuthMethod> = provider.auth_methods();
    let ids = methods
        .iter()
        .map(|method| method.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["api-key"]);

    // The generic provider exposes no balance endpoint.
    assert_eq!(
        provider.credits_capability(),
        CreditsCapability::Unavailable
    );
    let credits: Option<AccountCredits> = provider.account_credits(CancellationToken::new()).await;
    assert!(credits.is_none());
}
