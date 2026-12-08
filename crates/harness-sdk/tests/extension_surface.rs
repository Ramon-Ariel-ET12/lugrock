//! The SDK is usable on its own: a provider, a tool, a command, a policy and a
//! hook can be written against `harness-sdk` without naming the engine.
//!
//! This is a compile-time contract as much as a behavioural test: every path
//! below is an SDK path, and the wire adapters it uses are the engine's one
//! implementation re-exported here.

use std::sync::Arc;

use async_trait::async_trait;
use harness_sdk::Provider as _;
use harness_sdk::command::{Command, CommandContext, CommandDescriptor, CommandOutcome};
use harness_sdk::hook::{AgentHooks, BeforeToolCallContext, BeforeToolCallResult};
use harness_sdk::policy::{ExecutionContext, PolicyDecision, ToolPolicy, ToolRequest};
use harness_sdk::provider::generic::{
    AuthSpec, CatalogParser, CatalogSpec, CostPolicy, GenericProvider, ProviderProfile,
    RouteDefinition, SelectionPolicy,
};
use harness_sdk::provider::protocols::{chat, wire};
use harness_sdk::provider::transport::{SseEvent, SseStream, open_sse};
use harness_sdk::provider::{
    ApiFormat, AssistantMessage, CompletionRequest, ModelId, ModelInfo, ProviderError,
    ProviderEvent, ProviderId, ThinkingLevel,
};
use harness_sdk::tool::{Tool, ToolCallContext, ToolDescriptor, ToolResult};

fn model() -> ModelInfo {
    ModelInfo {
        id: ModelId::new("demo", "demo-model"),
        display_name: "Demo".into(),
        api_format: ApiFormat::OpenAiChatCompletions,
        context_window: 8_000,
        ..ModelInfo::default()
    }
}

fn request() -> CompletionRequest {
    CompletionRequest {
        model: model(),
        messages: vec![harness_sdk::Message::user_text("hello")],
        tools: Vec::new(),
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: None,
        session_id: None,
    }
}

#[test]
fn a_provider_builds_and_decodes_with_the_shared_adapters() {
    let body = chat::body(&request(), true);
    assert_eq!(body["stream"], true);

    let frames = vec![
        SseEvent {
            event: "message".into(),
            data: r#"{"choices":[{"delta":{"content":"hi"}}]}"#.into(),
        },
        SseEvent {
            event: "message".into(),
            data: "[DONE]".into(),
        },
    ];
    let stream: SseStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
    let message = AssistantMessage::pending(
        ApiFormat::OpenAiChatCompletions,
        ProviderId::new("demo"),
        "demo-model",
        ThinkingLevel::Off,
    );
    let mut events = chat::stream(stream, message);
    let collected = futures::executor::block_on(async {
        let mut collected = Vec::new();
        while let Some(event) = futures::StreamExt::next(&mut events).await {
            collected.push(event);
        }
        collected
    });
    assert!(matches!(
        collected.first(),
        Some(ProviderEvent::Start { .. })
    ));
    assert!(matches!(collected.last(), Some(ProviderEvent::Done { .. })));
}

/// A catalog parser written against the SDK only.
struct DemoCatalog;

impl CatalogParser for DemoCatalog {
    fn parse(&self, _body: &str) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![model()])
    }
}

#[test]
fn a_standard_provider_is_declared_as_a_profile() {
    let metadata = harness_sdk::ProviderMetadata {
        id: ProviderId::new("demo"),
        display_name: "Demo".into(),
        version: "0.1.0".into(),
    };
    let profile = ProviderProfile::new(
        metadata,
        CatalogSpec::new("http://localhost/models", Arc::new(DemoCatalog)),
    )
    .with_route(RouteDefinition::new(
        ApiFormat::OpenAiChatCompletions,
        "http://localhost/chat",
    ))
    .with_auth(AuthSpec::bearer(["DEMO_API_KEY"]))
    .with_cost(CostPolicy::strict())
    .with_selection(SelectionPolicy::verified_free_only());
    let provider = GenericProvider::new(profile);
    assert_eq!(provider.metadata().id.as_str(), "demo");
    assert!(provider.auth_methods().is_empty() || !provider.is_signed_in());
}

/// A provider implemented against the SDK only.
struct DemoProvider;

#[async_trait]
impl harness_sdk::Provider for DemoProvider {
    fn metadata(&self) -> harness_sdk::ProviderMetadata {
        harness_sdk::ProviderMetadata {
            id: ProviderId::new("demo"),
            display_name: "Demo".into(),
            version: "0.1.0".into(),
        }
    }

    async fn discover_models(
        &self,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(vec![model()])
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<harness_sdk::ProviderStream, ProviderError> {
        let stream: SseStream = Box::pin(futures::stream::empty());
        Ok(chat::stream(
            stream,
            AssistantMessage::pending(
                ApiFormat::OpenAiChatCompletions,
                ProviderId::new("demo"),
                "demo-model",
                ThinkingLevel::Off,
            ),
        ))
    }
}

/// A tool implemented against the SDK only.
struct EchoTool;

#[async_trait]
impl Tool for EchoTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "echo".into(),
            label: "Echo".into(),
            description: "echoes its input".into(),
            parameters: serde_json::json!({"type": "object"}),
            execution_mode: None,
        }
    }

    async fn execute(&self, _ctx: ToolCallContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

/// A command implemented against the SDK only.
struct HelloCommand;

#[async_trait]
impl Command for HelloCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("hello", "say hello").with_alias("hi")
    }

    async fn execute(&self, _context: CommandContext) -> CommandOutcome {
        CommandOutcome::notice("hello")
    }
}

/// A policy implemented against the SDK only.
#[derive(Debug)]
struct ReadOnlyPolicy;

#[async_trait]
impl ToolPolicy for ReadOnlyPolicy {
    fn id(&self) -> &'static str {
        "read-only"
    }

    async fn evaluate(&self, request: &ToolRequest, _ctx: &ExecutionContext) -> PolicyDecision {
        if request.tool == "write" {
            PolicyDecision::Deny(harness_sdk::PolicyDeny {
                rule: "read-only".into(),
                reason: "writing is disabled".into(),
            })
        } else {
            PolicyDecision::Allow
        }
    }
}

#[test]
fn every_extension_shape_is_implementable_from_the_sdk() {
    let _provider: Arc<dyn harness_sdk::Provider> = Arc::new(DemoProvider);
    let tool: Arc<dyn Tool> = Arc::new(EchoTool);
    assert_eq!(tool.descriptor().name, "echo");

    let command: Arc<dyn Command> = Arc::new(HelloCommand);
    assert!(command.descriptor().answers_to("hi"));

    let policy: Arc<dyn ToolPolicy> = Arc::new(ReadOnlyPolicy);
    assert_eq!(policy.id(), "read-only");

    // The hook types and the wire helpers are reachable too.
    let _hooks = AgentHooks::default();
    let _ = std::mem::size_of::<BeforeToolCallContext>();
    let _ = std::mem::size_of::<BeforeToolCallResult>();
    let config = harness_sdk::config::ExtensionConfig::new(std::collections::BTreeMap::from([(
        "base_url".to_string(),
        serde_json::json!("https://api.example"),
    )]));
    assert_eq!(config.get_str("base_url"), Some("https://api.example"));
}

/// The transport is callable directly, which is what a provider does.
#[test]
fn the_transport_is_part_of_the_sdk() {
    let _ = open_sse::<fn() -> reqwest::RequestBuilder>;
    let _ = std::mem::size_of::<wire::Pump>();
}
