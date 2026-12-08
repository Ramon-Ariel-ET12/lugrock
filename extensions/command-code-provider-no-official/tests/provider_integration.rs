//! Integration tests over the real HTTP path, with a wiremock gateway.
//!
//! These exercise the extension as a consumer of the harness contract: catalog
//! discovery, route selection, request encoding, SSE decoding, usage, error
//! envelopes and cancellation. No API key and no network are needed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use command_code_provider_no_official::CommandCodeExtension;
use command_code_provider_no_official::catalog::Route;
use command_code_provider_no_official::config::Config;
use command_code_provider_no_official::provider::CommandCodeProvider;
use futures::StreamExt;
use harness_sdk::{
    ApiFormat, AssistantMessage, CapabilityKind, CompletionRequest, Content, CostClass,
    ExtensionContext, ExtensionRegistrar, HarnessExtension, Message, Modality, ModelId, Provider,
    ProviderError, ProviderEvent, StopReason, Support, SystemMessage, ThinkingLevel,
    ToolDeclaration, ToolResultMessage,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn catalog_body() -> Value {
    json!({
        "object": "list",
        "data": [
            {
                "id": "recursive/flint-v1.0:free",
                "object": "model",
                "owned_by": "command-code",
                "name": "Flint",
                "created": 1,
                "context_length": 262_144,
                "supported_endpoints": ["/chat/completions", "/responses"]
            },
            {
                "id": "stealth/glyph-cluster:free",
                "object": "model",
                "name": "Glyph Cluster",
                "created": 2,
                "context_length": 256_000,
                "supported_endpoints": ["/chat/completions"]
            },
            {
                "id": "claude-test",
                "object": "model",
                "name": "Claude Test",
                "context_length": 1_000_000,
                "supported_endpoints": ["/messages"]
            },
            {
                "id": "gpt-test",
                "object": "model",
                "name": "GPT Test",
                "context_length": 400_000,
                "supported_endpoints": ["/responses"]
            },
            {
                "id": "no-route",
                "object": "model",
                "name": "No Route",
                "context_length": 1000,
                "supported_endpoints": []
            }
        ]
    })
}

async fn gateway() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/provider/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(catalog_body()))
        .mount(&server)
        .await;
    server
}

async fn provider(server: &MockServer) -> CommandCodeProvider {
    let config = Config::new("test-key", server.uri());
    CommandCodeProvider::load(config)
        .await
        .expect("provider loads")
}

/// A provider that may call models whose pricing the catalog does not publish.
async fn provider_allowing_paid(server: &MockServer) -> CommandCodeProvider {
    let mut config = Config::new("test-key", server.uri());
    config.allow_paid = true;
    CommandCodeProvider::load(config)
        .await
        .expect("provider loads")
}

fn request(model: &str, api: ApiFormat) -> CompletionRequest {
    CompletionRequest {
        model: harness_sdk::ModelInfo {
            id: ModelId::new("command-code", model),
            display_name: model.to_string(),
            api_format: api,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![Modality::Text],
            pricing: None,
            cost_class: CostClass::VerifiedFree,
            base_url: None,
            ..harness_sdk::ModelInfo::default()
        },
        messages: vec![
            Message::System(SystemMessage::text("be terse", 0)),
            Message::user_text("Reply with exactly: HARNESS_OK"),
        ],
        tools: vec![ToolDeclaration {
            name: "get_time".into(),
            description: "returns the time".into(),
            parameters: json!({"type": "object", "properties": {"tz": {"type": "string"}}}),
        }],
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: Some(64),
        session_id: None,
    }
}

struct TestRegistrar {
    providers: Mutex<Vec<Arc<dyn Provider>>>,
    frontends: Mutex<usize>,
}

impl ExtensionRegistrar for TestRegistrar {
    fn register_provider(
        &self,
        provider: Arc<dyn Provider>,
    ) -> Result<(), harness_sdk::ExtensionError> {
        self.providers.lock().unwrap().push(provider);
        Ok(())
    }

    fn register_frontend(
        &self,
        _frontend: Arc<dyn harness_sdk::Frontend>,
    ) -> Result<(), harness_sdk::ExtensionError> {
        *self.frontends.lock().unwrap() += 1;
        Ok(())
    }

    fn register_capability(
        &self,
        _capability: harness_sdk::Capability,
    ) -> Result<(), harness_sdk::ExtensionError> {
        Ok(())
    }
}

/// Extracts a setup error from `Provider::stream`, which returns a non-Debug stream.
fn stream_error(result: Result<harness_sdk::ProviderStream, ProviderError>) -> ProviderError {
    match result {
        Ok(_) => panic!("expected a setup error, got a stream"),
        Err(error) => error,
    }
}

async fn collect(stream: harness_sdk::ProviderStream) -> Vec<ProviderEvent> {
    stream.collect().await
}

fn final_message(events: &[ProviderEvent]) -> Arc<AssistantMessage> {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            ProviderEvent::Done { message } | ProviderEvent::Error { message } => {
                Some(message.clone())
            }
            _ => None,
        })
        .expect("a terminal event")
}

#[tokio::test]
async fn catalog_discovery_selects_the_free_model() {
    let server = gateway().await;
    let provider = provider(&server).await;
    let models = provider.catalog();
    assert_eq!(models.len(), 4, "the routeless model is dropped");
    let mut names = models
        .iter()
        .map(|model| model.id.model.as_str())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "claude-test",
            "gpt-test",
            "recursive/flint-v1.0:free",
            "stealth/glyph-cluster:free"
        ]
    );
    let find = |id: &str| {
        models
            .iter()
            .find(|model| model.id.model == id)
            .expect("a catalog entry")
    };
    let flint = find("recursive/flint-v1.0:free");
    assert_eq!(flint.context_window, 262_144);
    assert_eq!(flint.cost_class, CostClass::VerifiedFree);
    assert_eq!(flint.api_format, ApiFormat::OpenAiChatCompletions);
    assert_eq!(
        provider.selected_model().map(|id| id.model.clone()),
        Some("stealth/glyph-cluster:free".to_string()),
        "the preferred free model wins over an earlier free one"
    );

    let claude = find("claude-test");
    assert_eq!(claude.api_format, ApiFormat::AnthropicMessages);
    assert_eq!(
        claude.cost_class,
        CostClass::Unknown,
        "unpriced is not free"
    );
    let gpt = find("gpt-test");
    assert_eq!(gpt.api_format, ApiFormat::OpenAiResponses);
}

#[tokio::test]
async fn chat_completions_streams_text_reasoning_and_usage() {
    let server = gateway().await;
    let sse = concat!(
        "data: {\"id\":\"gen_1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"need\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"HARNESS\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"_OK\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":32,\"total_tokens\":42,\"prompt_tokens_details\":{\"cached_tokens\":0},\"completion_tokens_details\":{\"reasoning_tokens\":27},\"cache_creation_input_tokens\":0}}\n\n",
        "data: [DONE]\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .and(body_partial_json(json!({"stream": true})))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;

    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;

    let message = final_message(&events);
    assert_eq!(message.text_content(), "HARNESS_OK");
    assert_eq!(message.thinking_content(), "need");
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(message.usage.input, 10);
    assert_eq!(message.usage.output, 32);
    assert_eq!(message.usage.total_tokens, 42);
    assert_eq!(message.usage.reasoning, Some(27));
    assert!(events.iter().any(|event| matches!(
        event,
        ProviderEvent::BlockDelta {
            kind: harness_sdk::BlockKind::Text,
            ..
        }
    )));
}

#[tokio::test]
async fn chat_request_body_carries_tools_and_system_role() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .and(body_partial_json(json!({
            "model": "recursive/flint-v1.0:free",
            "stream": true,
            "max_tokens": 64,
            "messages": [
                {"role": "system", "content": "be terse"},
                {"role": "user", "content": [{"type": "text", "text": "Reply with exactly: HARNESS_OK"}]}
            ],
            "tools": [{"type": "function", "function": {"name": "get_time"}}]
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    // The body matcher above is the assertion: an unmatched request answers 404
    // and `stream()` would fail instead of returning events.
    assert!(!events.is_empty());
}

#[tokio::test]
async fn responses_stream_maps_events_and_function_calls() {
    let server = gateway().await;
    let sse = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"gen_2\"}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "event: response.reasoning.delta\ndata: {\"type\":\"response.reasoning.delta\",\"delta\":\"think\"}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"message\",\"id\":\"msg_1\"}}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"HARNESS_OK\"}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":47,\"total_tokens\":57,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens_details\":{\"reasoning_tokens\":0}}}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/provider/v1/responses"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;

    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request("recursive/flint-v1.0:free", ApiFormat::OpenAiResponses),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    let message = final_message(&events);
    assert_eq!(message.text_content(), "HARNESS_OK");
    assert_eq!(message.thinking_content(), "think");
    assert_eq!(message.usage.input, 10);
    assert_eq!(message.usage.total_tokens, 57);
}

#[tokio::test]
async fn messages_route_is_used_only_when_advertised() {
    let server = gateway().await;
    let sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":2}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"HARNESS_OK\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/provider/v1/messages"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;

    let provider = provider_allowing_paid(&server).await;
    let events = collect(
        provider
            .stream(
                request("claude-test", ApiFormat::AnthropicMessages),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    let message = final_message(&events);
    assert_eq!(message.text_content(), "HARNESS_OK");
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(message.usage.input, 9);
    assert_eq!(message.usage.output, 4);
    assert_eq!(message.usage.cache_read, 2);
}

#[tokio::test]
async fn wrong_route_for_a_model_is_refused_before_the_request() {
    let server = gateway().await;
    let provider = provider(&server).await;
    let error = stream_error(
        provider
            .stream(
                request("claude-test", ApiFormat::OpenAiChatCompletions),
                CancellationToken::new(),
            )
            .await,
    );
    match error {
        ProviderError::UnsupportedModel { model, message } => {
            assert_eq!(model, "claude-test");
            assert!(message.contains("does not serve"));
        }
        other => panic!("expected UnsupportedModel, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_model_is_refused_before_the_request() {
    let server = gateway().await;
    let provider = provider(&server).await;
    let error = stream_error(
        provider
            .stream(
                request("ghost-model", ApiFormat::OpenAiChatCompletions),
                CancellationToken::new(),
            )
            .await,
    );
    assert!(matches!(
        error,
        ProviderError::UnsupportedModel { model, .. } if model == "ghost-model"
    ));
}

#[tokio::test]
async fn paid_model_is_refused_without_the_opt_in() {
    let server = gateway().await;
    let provider = provider(&server).await;
    let error = stream_error(
        provider
            .stream(
                request("gpt-test", ApiFormat::OpenAiResponses),
                CancellationToken::new(),
            )
            .await,
    );
    assert!(error.to_string().contains("CMD_ALLOW_PAID"));
}

#[tokio::test]
async fn zdr_header_is_sent_when_enabled() {
    let server = gateway().await;
    let mut config = Config::new("test-key", server.uri());
    config.zdr = true;
    let provider = CommandCodeProvider::load(config).await.expect("loads");

    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .and(header("x-cmd-zdr", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let events = collect(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    assert!(!events.is_empty());
}

#[tokio::test]
async fn zdr_refusal_is_surfaced_with_its_code() {
    let server = gateway().await;
    let mut config = Config::new("test-key", server.uri());
    config.zdr = true;
    let provider = CommandCodeProvider::load(config).await.expect("loads");

    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(422).set_body_json(json!({
            "error": {
                "message": "This model has no zero-data-retention upstream.",
                "type": "invalid_request_error",
                "code": "cmd_zdr_no_providers"
            }
        })))
        .mount(&server)
        .await;

    let error = stream_error(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await,
    );
    match error {
        ProviderError::Refused { code, message, .. } => {
            assert!(message.contains("zero-data-retention"));
            assert_eq!(code.as_deref(), Some("cmd_zdr_no_providers"));
        }
        other => panic!("expected a ZDR error, got {other:?}"),
    }
}

#[tokio::test]
async fn unauthorized_response_becomes_an_auth_error() {
    let server = gateway().await;
    let provider = provider(&server).await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "success": false,
            "error": {"code": "UNAUTHORIZED", "status": 401, "message": "Invalid 'Authorization' header or token."}
        })))
        .mount(&server)
        .await;

    let error = stream_error(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await,
    );
    assert!(matches!(error, ProviderError::Auth { .. }));
}

#[tokio::test]
async fn unsupported_model_response_keeps_its_message() {
    let server = gateway().await;
    let provider = provider(&server).await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "Model \"x\" is not supported on this endpoint.",
                "type": "invalid_request_error",
                "code": "unsupported_model"
            }
        })))
        .mount(&server)
        .await;
    let error = stream_error(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await,
    );
    let text = error.to_string();
    assert!(text.contains("not supported on this endpoint"));
}

#[tokio::test]
async fn cancellation_while_waiting_for_headers_returns_cancelled() {
    let server = gateway().await;
    let provider = provider(&server).await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_delay(std::time::Duration::from_secs(30))
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let cancel = CancellationToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        token.cancel();
    });
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        provider.stream(
            request(
                "recursive/flint-v1.0:free",
                ApiFormat::OpenAiChatCompletions,
            ),
            cancel,
        ),
    )
    .await
    .expect("cancellation must not hang the connect");
    assert!(matches!(stream_error(error), ProviderError::Cancelled));
}

#[tokio::test]
async fn catalog_failure_fails_initialization_with_an_actionable_message() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/provider/v1/models"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
        .mount(&server)
        .await;

    let Err(error) = CommandCodeProvider::load(Config::new("key", server.uri())).await else {
        panic!("expected the catalog failure to fail initialization");
    };
    let text = error.to_string();
    assert!(text.contains("HTTP 503"), "got: {text}");
    assert!(text.contains("upstream down"));
}

#[tokio::test]
async fn a_missing_api_key_is_a_sign_in_state_not_a_configuration_error() {
    // The app must come up without a key: refusing to start left the user with
    // nothing to log in to.
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    map.insert("CMD_ZDR".into(), "1".into());
    let config = Config::from_lookup(|key| map.get(key).cloned()).expect("config without a key");
    assert_eq!(config.api_key, None);
    assert!(config.zdr, "the rest of the configuration still applies");
}

#[tokio::test]
async fn an_unsigned_provider_lists_the_free_models_from_the_public_catalog() {
    // The default provider on a fresh install has no key. The catalog is public,
    // so the free models have to be listed and one picked: the user needs
    // something to select before /login, and only the request needs the key.
    let server = gateway().await;
    let mut config = Config::new("key", server.uri());
    config.api_key = None;
    let provider = CommandCodeProvider::load(config)
        .await
        .expect("the public catalog loads without a key");

    let models = provider
        .discover_models(CancellationToken::new())
        .await
        .expect("the catalog is served without a key");
    assert!(!models.is_empty());
    let free = models
        .iter()
        .filter(|model| model.cost_class == CostClass::VerifiedFree)
        .count();
    assert!(free > 0, "at least one free model is listed");
    assert!(
        provider
            .default_model()
            .is_some_and(|id| id.model.contains(":free")),
        "the default model is one of the free ones"
    );
    assert!(!provider.is_signed_in());
    let readiness = provider.readiness().expect("the sign-in note");
    assert!(readiness.contains("/login"), "got: {readiness}");

    // A request is the part that needs the credential, and it fails as auth
    // rather than as a catalog or transport problem.
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({
            "success": false,
            "error": {"code": "UNAUTHORIZED", "status": 401, "message": "Invalid 'Authorization' header or token."}
        })))
        .mount(&server)
        .await;
    let model = models
        .into_iter()
        .find(|model| model.cost_class == CostClass::VerifiedFree)
        .expect("a free model");
    let request = CompletionRequest {
        model,
        messages: Vec::new(),
        tools: Vec::new(),
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: None,
        session_id: None,
    };
    let Err(error) = provider.stream(request, CancellationToken::new()).await else {
        panic!("an unsigned request is refused");
    };
    assert!(matches!(error, ProviderError::Auth { .. }), "got: {error}");
}

#[tokio::test]
async fn adopting_a_credential_after_a_keyless_catalog_keeps_the_stream_working() {
    // The runtime adopts a stored credential right after the catalog is loaded.
    // The catalog is public and unchanged by that, so the model index must not
    // be cleared: clearing it made the next request fail as
    // "model is not in the current Command Code catalog".
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"HARNESS_OK\"}}]}\n\n                     data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n                     data: [DONE]\n\n",
                ),
        )
        .mount(&server)
        .await;

    let mut config = Config::new("unused", server.uri());
    config.api_key = None;
    let provider = CommandCodeProvider::load(config)
        .await
        .expect("the public catalog loads without a key");
    provider.set_credential(harness_sdk::Credential::new(
        harness_sdk::ProviderId::new("command-code"),
        "api-key",
        "adopted-key",
    ));
    let events = collect(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("the model is still in the catalog after adoption"),
    )
    .await;
    assert_eq!(final_message(&events).text_content(), "HARNESS_OK");
}

#[tokio::test]
async fn env_lookup_reads_every_documented_variable() {
    let map: BTreeMap<String, String> = [
        ("COMMAND_CODE_API_KEY", "k"),
        ("CMD_ZDR", "1"),
        ("CMD_MODELS_URL", "https://example.test/models"),
        ("CMD_MODEL", "recursive/flint-v1.0:free"),
        ("CMD_ALLOW_PAID", "1"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    let config = Config::from_lookup(|key| map.get(key).cloned()).expect("config");
    assert_eq!(config.api_key.as_deref(), Some("k"));
    assert!(config.zdr);
    assert_eq!(config.models_url, "https://example.test/models");
    assert_eq!(config.model.as_deref(), Some("recursive/flint-v1.0:free"));
    assert!(config.allow_paid);
}

#[tokio::test]
async fn extension_initialization_registers_the_provider() {
    let server = gateway().await;

    let registrar = Arc::new(TestRegistrar {
        providers: Mutex::new(Vec::new()),
        frontends: Mutex::new(0),
    });
    let extension = CommandCodeExtension::with_config(Config::new("key", server.uri()));
    let context = ExtensionContext::new(
        "command-code-provider-no-official",
        harness_sdk::ExtensionConfig::default(),
        CancellationToken::new(),
        registrar.clone(),
    );
    extension.initialize(&context).await.expect("initializes");

    let provider = {
        let providers = registrar.providers.lock().unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].metadata().id.as_str(), "command-code");
        assert_eq!(providers[0].metadata().display_name, "Command Code");
        assert_eq!(
            providers[0].default_model().map(|id| id.model),
            Some("stealth/glyph-cluster:free".to_string())
        );
        assert_eq!(
            providers[0].credits_capability(),
            harness_sdk::CreditsCapability::Unavailable
        );
        providers[0].clone()
    };
    assert_eq!(
        extension.manifest().capabilities,
        vec![CapabilityKind::Provider]
    );
    let frontend_count = *registrar.frontends.lock().unwrap();
    assert_eq!(frontend_count, 0);

    // The core's initial catalog load calls discover_models, which returns the
    // catalog initialize already fetched: no duplicate startup request.
    let requests = server.received_requests().await.expect("recorded").len();
    provider
        .discover_models(CancellationToken::new())
        .await
        .expect("cached discovery");
    assert_eq!(
        server.received_requests().await.expect("recorded").len(),
        requests,
        "initial discovery is served from the cache"
    );
}

#[tokio::test]
async fn tool_results_and_images_are_encoded_for_chat() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .and(body_partial_json(json!({
            "messages": [
                {"role": "system"},
                {"role": "user"},
                {"role": "assistant", "content": "calling", "tool_calls": [{"id": "call_1"}]},
                {"role": "tool", "tool_call_id": "call_1", "content": "12:00"}
            ]
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let provider = provider(&server).await;
    let mut request = request(
        "recursive/flint-v1.0:free",
        ApiFormat::OpenAiChatCompletions,
    );
    let mut assistant = AssistantMessage::pending(
        ApiFormat::OpenAiChatCompletions,
        ModelId::new("command-code", "m").provider,
        "recursive/flint-v1.0:free",
        ThinkingLevel::Off,
    );
    assistant.content.push(Content::text("calling"));
    assistant
        .content
        .push(Content::ToolCall(harness_sdk::ToolCall::new(
            "call_1",
            "get_time",
            json!({"tz": "UTC"}),
        )));
    request.messages.push(Message::Assistant(assistant));
    request
        .messages
        .push(Message::ToolResult(ToolResultMessage {
            tool_call_id: "call_1".into(),
            tool_name: "get_time".into(),
            content: vec![Content::text("12:00")],
            details: None,
            usage: None,
            is_error: false,
            duration_ms: None,
            timestamp: 0,
        }));

    let events = collect(
        provider
            .stream(request, CancellationToken::new())
            .await
            .expect("stream starts"),
    )
    .await;
    assert!(!events.is_empty());
}

#[tokio::test]
async fn route_mapping_is_exported_for_the_composition_layer() {
    assert_eq!(
        Route::from_api_format(&ApiFormat::OpenAiChatCompletions),
        Some(Route::ChatCompletions)
    );
    assert_eq!(
        Route::from_api_format(&ApiFormat::OpenAiResponses),
        Some(Route::Responses)
    );
    assert_eq!(
        Route::from_api_format(&ApiFormat::AnthropicMessages),
        Some(Route::Messages)
    );
    assert_eq!(Route::from_api_format(&ApiFormat::Other("x".into())), None);
}

// ------------------------------------------------------- catalog metadata

#[tokio::test]
async fn catalog_maps_published_metadata_without_inventing_capabilities() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/provider/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            "data": [
                {
                    "id": "vendor/rich",
                    "name": "Rich",
                    "description": "a rich descriptor",
                    "family": "vendor",
                    "version": "2.1",
                    "context_length": 500_000,
                    "max_output_tokens": 64_000,
                    "max_input_tokens": 400_000,
                    "supported_endpoints": ["/chat/completions", "/responses"],
                    "reasoning": true,
                    "reasoning_levels": ["low", "high"],
                    "tool_calls": true,
                    "modalities": {"input": ["text", "image"]},
                    "pricing": {"input": 1.0, "output": 2.0},
                    "created": 7,
                    "owned_by": "vendor",
                    "future_field": {"kept": true}
                },
                {
                    "id": "vendor/plain",
                    "supported_endpoints": ["/messages"]
                }
            ]
        })))
        .mount(&server)
        .await;
    let provider = provider_allowing_paid(&server).await;
    let models = provider.catalog();
    let rich = models
        .iter()
        .find(|model| model.id.model == "vendor/rich")
        .expect("rich model");
    assert_eq!(rich.description.as_deref(), Some("a rich descriptor"));
    assert_eq!(rich.family.as_deref(), Some("vendor"));
    assert_eq!(rich.version.as_deref(), Some("2.1"));
    assert_eq!(rich.max_input_tokens, Some(400_000));
    assert_eq!(rich.max_output_tokens, Some(64_000));
    assert_eq!(rich.api_format, ApiFormat::OpenAiChatCompletions);
    assert_eq!(
        rich.supported_protocols,
        vec![ApiFormat::OpenAiChatCompletions, ApiFormat::OpenAiResponses]
    );
    assert_eq!(rich.capabilities.reasoning, Support::Supported);
    assert_eq!(
        rich.capabilities.reasoning_levels,
        vec!["low".to_string(), "high".to_string()]
    );
    assert_eq!(rich.capabilities.tool_calls, Support::Supported);
    assert_eq!(rich.capabilities.vision, Support::Supported);
    assert!(rich.supports_images());
    let pricing = rich.pricing.as_ref().expect("priced");
    assert_eq!(pricing.currency, "USD");
    assert_eq!(pricing.input, Some(1.0));
    assert_eq!(pricing.cache_read, None, "unpublished is not zero");
    assert_eq!(rich.cost_class, CostClass::Priced);
    let metadata = rich
        .provider_metadata
        .as_ref()
        .expect("unknown fields kept");
    assert_eq!(metadata["future_field"]["kept"], true);

    let plain = models
        .iter()
        .find(|model| model.id.model == "vendor/plain")
        .expect("plain model");
    assert_eq!(plain.api_format, ApiFormat::AnthropicMessages);
    assert_eq!(plain.capabilities.reasoning, Support::Unknown);
    assert_eq!(plain.capabilities.tool_calls, Support::Unknown);
    assert_eq!(plain.capabilities.vision, Support::Unknown);
    assert_eq!(plain.supported_modalities, vec![Modality::Text]);
    assert!(!plain.supports_reasoning);
    assert_eq!(plain.cost_class, CostClass::Unknown);
}

#[tokio::test]
async fn catalog_refresh_replaces_the_live_catalog_and_keeps_defaults_on_failure() {
    let server = gateway().await;
    let provider = provider(&server).await;
    assert!(
        provider
            .catalog()
            .iter()
            .any(|model| model.id.model == "recursive/flint-v1.0:free")
    );

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/provider/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "vendor/new:free", "name": "New", "context_length": 10,
                 "supported_endpoints": ["/chat/completions"]}
            ]
        })))
        .mount(&server)
        .await;
    let refreshed = provider
        .refresh_models(CancellationToken::new())
        .await
        .expect("refresh succeeds");
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].id.model, "vendor/new:free");
    assert!(provider.fetched_at().is_some());
    assert!(
        provider
            .catalog()
            .iter()
            .all(|model| model.id.model != "recursive/flint-v1.0:free"),
        "the refreshed catalog replaced the old one"
    );

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/provider/v1/models"))
        .respond_with(ResponseTemplate::new(503).set_body_string("offline"))
        .mount(&server)
        .await;
    let error = provider
        .refresh_models(CancellationToken::new())
        .await
        .expect_err("refresh fails");
    assert!(error.to_string().contains("offline") || error.to_string().contains("503"));
    assert_eq!(
        provider.catalog().len(),
        1,
        "a failed refresh keeps the previous catalog"
    );
    assert_eq!(provider.catalog()[0].id.model, "vendor/new:free");
}

#[tokio::test]
async fn discovery_uses_the_cached_catalog_without_another_request() {
    let server = gateway().await;
    let provider = provider(&server).await;
    let requests_after_load = server.received_requests().await.expect("recorded").len();
    assert_eq!(requests_after_load, 1);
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
        1,
        "discover_models never re-fetches"
    );
}

#[tokio::test]
async fn an_oversized_request_body_is_refused_before_sending() {
    let server = gateway().await;
    let mut config = Config::new("test-key", server.uri());
    config.body_limit_bytes = 16;
    let provider = CommandCodeProvider::load(config).await.expect("loads");
    let error = stream_error(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await,
    );
    assert!(matches!(error, ProviderError::RequestTooLarge { .. }));
    assert!(error.to_string().contains("32 MiB") || error.to_string().contains("byte limit"));
}

// ---------------------------------------------------------------- retries

#[tokio::test]
async fn a_rate_limit_is_retried_and_then_succeeds() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({
            "error": {"message": "slow down", "type": "rate_limit_error"}
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string("data: [DONE]\n\n"),
        )
        .mount(&server)
        .await;

    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("retry eventually succeeds"),
    )
    .await;
    assert!(matches!(events.last(), Some(ProviderEvent::Done { .. })));
}

#[tokio::test]
async fn a_rejected_request_is_not_retried() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "bad request", "type": "invalid_request_error"}
        })))
        .mount(&server)
        .await;
    let provider = provider(&server).await;
    let error = stream_error(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await,
    );
    assert!(matches!(error, ProviderError::InvalidRequest { .. }));
    assert_eq!(
        server.received_requests().await.expect("recorded").len(),
        2,
        "one catalog GET and exactly one POST"
    );
}

#[tokio::test]
async fn permission_failures_are_classified() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {"message": "add credits", "code": "upgrade_required"}
        })))
        .mount(&server)
        .await;
    let provider = provider(&server).await;
    let error = stream_error(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await,
    );
    match error {
        ProviderError::PermissionDenied { status, code, .. } => {
            assert_eq!(status, 403);
            assert_eq!(code.as_deref(), Some("upgrade_required"));
        }
        other => panic!("expected PermissionDenied, got {other:?}"),
    }
}

// --------------------------------------------------------- protocol details

#[tokio::test]
async fn messages_route_sends_the_anthropic_version_header() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/messages"))
        .and(header("authorization", "Bearer test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                )),
        )
        .mount(&server)
        .await;
    let provider = provider_allowing_paid(&server).await;
    let events = collect(
        provider
            .stream(
                request("claude-test", ApiFormat::AnthropicMessages),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    assert!(matches!(events.last(), Some(ProviderEvent::Done { .. })));
}

#[tokio::test]
async fn responses_reasoning_item_does_not_duplicate_a_function_call() {
    let server = gateway().await;
    let sse = concat!(
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\"}}\n\n",
        "event: response.reasoning_text.delta\ndata: {\"type\":\"response.reasoning_text.delta\",\"delta\":\"think\"}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_time\",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"tz\\\":\"}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"tz\\\":\\\"UTC\\\"}\"}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_time\",\"arguments\":\"{\\\"tz\\\":\\\"UTC\\\"}\"}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/provider/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;
    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request("recursive/flint-v1.0:free", ApiFormat::OpenAiResponses),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    let calls = events
        .iter()
        .filter_map(|event| match event {
            ProviderEvent::ToolCallEnd { tool_call, .. } => Some(tool_call.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls.len(),
        1,
        "one call, not a duplicate from output_item.done"
    );
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].arguments, json!({"tz": "UTC"}));
    let message = final_message(&events);
    assert_eq!(message.stop_reason, StopReason::ToolUse);
    assert_eq!(message.thinking_content(), "think");
}

#[tokio::test]
async fn responses_incomplete_reports_length() {
    let server = gateway().await;
    let sse = concat!(
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"
    );
    Mock::given(method("POST"))
        .and(path("/provider/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&server)
        .await;
    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request("recursive/flint-v1.0:free", ApiFormat::OpenAiResponses),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    let message = final_message(&events);
    assert_eq!(message.stop_reason, StopReason::Length);
    assert_eq!(message.text_content(), "partial");
}

#[tokio::test]
async fn a_stream_that_ends_without_a_terminal_event_is_an_error() {
    let server = gateway().await;
    Mock::given(method("POST"))
        .and(path("/provider/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
                ),
        )
        .mount(&server)
        .await;
    let provider = provider(&server).await;
    let events = collect(
        provider
            .stream(
                request(
                    "recursive/flint-v1.0:free",
                    ApiFormat::OpenAiChatCompletions,
                ),
                CancellationToken::new(),
            )
            .await
            .expect("stream starts"),
    )
    .await;
    match events.last() {
        Some(ProviderEvent::Error { message }) => {
            assert_eq!(message.stop_reason, StopReason::Error);
            assert!(
                message
                    .error_message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("terminal event")
            );
        }
        other => panic!("expected an error, got {other:?}"),
    }
}
