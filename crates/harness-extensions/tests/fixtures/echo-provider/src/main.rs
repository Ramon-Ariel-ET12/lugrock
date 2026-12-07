//! A provider extension used by the host tests.
//!
//! It answers from memory: one model, two text deltas, one sign-in method that
//! asks for a key. It also misbehaves on request, because the host has to handle
//! a package that lies about its contract version or exits immediately.

use std::sync::Arc;

use futures_util::StreamExt as _;
use harness_api::{
    ApiFormat, AssistantMessage, AuthInteraction, AuthMethod, AuthMethodKind, CompletionRequest,
    Credential, InteractionAnswer, InteractionOutcome, InteractionRequest, ModelId, ModelInfo,
    Provider, ProviderError, ProviderEvent, ProviderMetadata, ProviderStream, StopReason, TextSpec,
    ThinkingLevel,
};

fn main() {
    let mut api_version = harness_api::API_VERSION.to_string();
    let mut exit_immediately = false;
    let mut die_mid_stream = false;
    for argument in std::env::args().skip(1) {
        match argument.as_str() {
            "--api-version" => api_version = "99".to_string(),
            "--exit" => exit_immediately = true,
            "--die-mid-stream" => die_mid_stream = true,
            _ => {}
        }
    }
    if exit_immediately {
        std::process::exit(0);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let identity = harness_extension_protocol::ExtensionIdentity {
        id: "echo-provider".to_string(),
        name: "Echo".to_string(),
        version: "0.1.0".to_string(),
        description: "streams from memory".to_string(),
    };
    let provider: Arc<dyn Provider> = Arc::new(Echo { die_mid_stream });
    let result = runtime.block_on(harness_extension_protocol::serve_with_api(
        identity,
        provider,
        &api_version,
    ));
    std::process::exit(i32::from(result.is_err()));
}

struct Echo {
    /// Exit after the first event, so the host has to synthesize a terminal
    /// error for a stream that stopped without one.
    die_mid_stream: bool,
}

impl Echo {
    fn model() -> ModelInfo {
        ModelInfo {
            id: ModelId::parse("echo-provider/echo").expect("a model id"),
            display_name: "Echo".to_string(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 8_192,
            ..ModelInfo::default()
        }
    }
}

#[async_trait::async_trait]
impl Provider for Echo {
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            id: harness_api::ProviderId::new("echo-provider"),
            display_name: "Echo".to_string(),
            version: "0.1.0".to_string(),
        }
    }

    async fn discover_models(
        &self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        Ok(vec![Self::model()])
    }

    fn default_model(&self) -> Option<ModelId> {
        Some(ModelId::parse("echo-provider/echo").expect("a model id"))
    }

    fn readiness(&self) -> Option<String> {
        None
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let mut message = AssistantMessage::pending(
            request.model.api_format.clone(),
            harness_api::ProviderId::new("echo-provider"),
            request.model.id.model.clone(),
            ThinkingLevel::Off,
        );
        let model = request.model.clone();
        let events = vec![
            ProviderEvent::Start {
                partial: Arc::new(message.clone()),
            },
            ProviderEvent::BlockDelta {
                index: 0,
                kind: harness_api::BlockKind::Text,
                delta: "hello".to_string(),
                partial: Arc::new(message.clone()),
            },
            ProviderEvent::BlockDelta {
                index: 0,
                kind: harness_api::BlockKind::Text,
                delta: " world".to_string(),
                partial: Arc::new(message.clone()),
            },
        ];
        if self.die_mid_stream {
            let starting = events.into_iter().take(1).collect::<Vec<_>>();
            let ending = futures_util::stream::once(async move {
                // Give the protocol writer a moment to flush the start frame:
                // this is a death *during* the stream, not before it.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                std::process::exit(0);
            })
            .filter_map(|()| async { None::<ProviderEvent> });
            return Ok(Box::pin(futures_util::stream::iter(starting).chain(ending)));
        }
        message.content = vec![harness_api::Content::text("hello world")];
        message.stop_reason = StopReason::Stop;
        message.model = model.id.model.clone();
        let done = ProviderEvent::Done {
            message: Arc::new(message),
        };
        let mut all = events;
        all.push(done);
        Ok(Box::pin(futures_stream(all)))
    }

    async fn verify_credential(&self, credential: &Credential) -> Result<(), String> {
        if credential.secret == "good" {
            Ok(())
        } else {
            Err("that key was rejected".to_string())
        }
    }

    fn auth_methods(&self) -> Vec<AuthMethod> {
        vec![AuthMethod {
            id: "api-key".to_string(),
            label: "Sign in with an API key".to_string(),
            description: Some("Paste one".to_string()),
            kind: AuthMethodKind::ApiKey,
            login: Arc::new(|interaction: Arc<dyn AuthInteraction>| {
                Box::pin(async move {
                    let request = InteractionRequest::text(
                        harness_api::InteractionOrigin::new("echo-provider"),
                        "API key",
                        TextSpec::new("API key").secret(),
                    );
                    match interaction.ask(request).await? {
                        InteractionOutcome::Responded {
                            answer: InteractionAnswer::Text { value },
                        } => Ok(Credential::new(
                            harness_api::ProviderId::new("echo-provider"),
                            "api-key",
                            value,
                        )
                        .labelled("a pasted key")),
                        _ => Err(harness_api::HarnessError::Message(
                            "no key was pasted".to_string(),
                        )),
                    }
                })
            }),
        }]
    }
}

fn futures_stream(events: Vec<ProviderEvent>) -> impl futures_util::Stream<Item = ProviderEvent> {
    futures_util::stream::iter(events)
}
