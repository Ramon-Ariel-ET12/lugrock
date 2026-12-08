//! Test support: a scripted mock provider, a test tool, and event helpers.
//!
//! The mock provider produces the same normalised event stream a real provider
//! extension produces, so the loop is exercised through the public provider
//! contract and not through a special case.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use harness_core::api::{
    AccountCredits, AgentEvent, ApiFormat, AssistantMessage, Content, CostClass, CreditsCapability,
    ExtensionContext, ExtensionError, ExtensionManifest, HarnessEvent, HarnessExtension, Message,
    Modality, ModelId, ModelInfo, Provider, ProviderError, ProviderEvent, ProviderMetadata,
    ProviderStream, Subscription, ThinkingContent, ToolCall, ToolCallContext, ToolDescriptor,
    ToolExecutionMode, ToolResult, Usage,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------- models

/// Model metadata for tests.
#[must_use]
pub fn model(id: &str) -> ModelInfo {
    ModelInfo {
        id: ModelId::new("mock", id),
        display_name: format!("Mock {id}"),
        api_format: ApiFormat::OpenAiChatCompletions,
        context_window: 200_000,
        max_output_tokens: Some(256),
        supports_reasoning: true,
        supported_modalities: vec![Modality::Text],
        pricing: None,
        cost_class: CostClass::VerifiedFree,
        base_url: None,
        ..ModelInfo::default()
    }
}

/// A model with published pricing, for cost assertions.
#[must_use]
pub fn priced_model(id: &str) -> ModelInfo {
    let mut model = model(id);
    model.pricing = Some(harness_core::api::ModelPricing::per_mtok_usd(
        1.0, 2.0, 0.0, 0.0,
    ));
    model.cost_class = CostClass::Priced;
    model
}

// ---------------------------------------------------------------- scripts

/// One scripted provider response.
#[derive(Clone, Debug)]
pub struct TurnScript {
    /// Reasoning chunks, streamed before text.
    pub thinking: Vec<String>,
    /// Text chunks.
    pub text: Vec<String>,
    /// Tool calls emitted at the end of the message.
    pub tool_calls: Vec<ToolCall>,
    /// Stop reason of the final message.
    pub stop_reason: harness_core::api::StopReason,
    /// Usage attached to the final message.
    pub usage: Usage,
    /// Return this error from `stream()` instead of producing a stream.
    pub fail_with: Option<ProviderError>,
    /// Wait for cancellation after the start event, then report an abort.
    pub hang: bool,
    /// Wait for cancellation before returning a stream, like a slow connect.
    pub slow_connect: bool,
    /// Panic inside `stream()`, standing in for a bug in an extension's provider.
    pub panic: bool,
}

impl Default for TurnScript {
    fn default() -> Self {
        Self {
            thinking: Vec::new(),
            text: Vec::new(),
            tool_calls: Vec::new(),
            stop_reason: harness_core::api::StopReason::Stop,
            usage: Usage::new(10, 5, 15),
            fail_with: None,
            hang: false,
            slow_connect: false,
            panic: false,
        }
    }
}

impl TurnScript {
    /// A request that waits for cancellation before the response headers.
    #[must_use]
    pub fn slow_connect() -> Self {
        Self {
            slow_connect: true,
            ..Self::default()
        }
    }

    /// A response made of text chunks.
    #[must_use]
    pub fn text(chunks: &[&str]) -> Self {
        Self {
            text: chunks.iter().map(|chunk| (*chunk).to_string()).collect(),
            ..Self::default()
        }
    }

    /// A response with reasoning followed by text.
    #[must_use]
    pub fn thinking(thinking: &[&str], text: &[&str]) -> Self {
        Self {
            thinking: thinking.iter().map(|chunk| (*chunk).to_string()).collect(),
            text: text.iter().map(|chunk| (*chunk).to_string()).collect(),
            ..Self::default()
        }
    }

    /// A response that requests tool calls.
    #[must_use]
    pub fn tools(calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls: calls,
            stop_reason: harness_core::api::StopReason::ToolUse,
            ..Self::default()
        }
    }

    /// A response truncated by the output token limit, carrying tool calls.
    #[must_use]
    pub fn truncated(calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls: calls,
            stop_reason: harness_core::api::StopReason::Length,
            ..Self::default()
        }
    }

    /// A response that waits for cancellation.
    #[must_use]
    pub fn hanging() -> Self {
        Self {
            hang: true,
            ..Self::default()
        }
    }

    /// A provider that panics while the run is live.
    #[must_use]
    pub fn panicking() -> Self {
        Self {
            panic: true,
            ..Self::default()
        }
    }

    /// A response whose `stream()` call fails.
    #[must_use]
    pub fn failing(error: ProviderError) -> Self {
        Self {
            fail_with: Some(error),
            ..Self::default()
        }
    }

    /// Overrides the usage.
    #[must_use]
    pub fn usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }
}

enum MockEvent {
    Provider(ProviderEvent),
    Hang,
}

/// A scripted provider.
pub struct MockProvider {
    models: Vec<ModelInfo>,
    default_model: Option<ModelId>,
    scripts: Mutex<Vec<TurnScript>>,
    requests: Mutex<Vec<harness_core::api::CompletionRequest>>,
    credits: Option<AccountCredits>,
}

impl std::fmt::Debug for MockProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockProvider")
            .field("models", &self.models.len())
            .finish_non_exhaustive()
    }
}

impl MockProvider {
    /// Creates a provider serving one model.
    #[must_use]
    pub fn new(scripts: Vec<TurnScript>) -> Arc<Self> {
        let mut tiny = model("tiny");
        tiny.context_window = 1_000;
        Arc::new(Self {
            models: vec![model("main"), priced_model("priced"), tiny],
            default_model: Some(ModelId::new("mock", "main")),
            scripts: Mutex::new(scripts),
            requests: Mutex::new(Vec::new()),
            credits: None,
        })
    }

    /// Creates a provider with catalogue credits.
    #[must_use]
    pub fn with_credits(scripts: Vec<TurnScript>, remaining: f64) -> Arc<Self> {
        Arc::new(Self {
            models: vec![model("main")],
            default_model: Some(ModelId::new("mock", "main")),
            scripts: Mutex::new(scripts),
            requests: Mutex::new(Vec::new()),
            credits: Some(AccountCredits {
                remaining: Some(remaining),
                currency: "USD".into(),
                source: "mock".into(),
            }),
        })
    }

    /// Requests the provider received, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<harness_core::api::CompletionRequest> {
        self.scripts_lock_requests().clone()
    }

    fn scripts_lock_requests(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<harness_core::api::CompletionRequest>> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn next_script(&self) -> TurnScript {
        let mut scripts = self
            .scripts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if scripts.is_empty() {
            TurnScript::text(&["(no script)"])
        } else {
            scripts.remove(0)
        }
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            id: "mock".into(),
            display_name: "Mock Provider".into(),
            version: "0.1.0".into(),
        }
    }

    async fn discover_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(self.models.clone())
    }

    fn default_model(&self) -> Option<ModelId> {
        self.default_model.clone()
    }

    async fn stream(
        &self,
        request: harness_core::api::CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.scripts_lock_requests().push(request.clone());
        let script = self.next_script();
        assert!(!script.panic, "the scripted provider panicked on purpose");
        if script.slow_connect {
            cancel.cancelled().await;
            return Err(ProviderError::Cancelled);
        }
        if let Some(error) = script.fail_with {
            return Err(error);
        }
        let events = build_events(&script, &request);
        let stream =
            futures::stream::unfold(MockState::Events(events.into_iter()), |state| async move {
                match state {
                    MockState::Events(mut iter) => {
                        let event = iter.next()?;
                        match event {
                            MockEvent::Provider(event) => Some((event, MockState::Events(iter))),
                            MockEvent::Hang => {
                                // A provider that ignores cancellation: the core must
                                // still abort, because it races the stream against the token.
                                futures::future::pending::<Option<(ProviderEvent, MockState)>>()
                                    .await
                            }
                        }
                    }
                    MockState::Done => None,
                }
            });
        let _ = cancel;
        Ok(Box::pin(stream))
    }

    async fn account_credits(&self, _cancel: CancellationToken) -> Option<AccountCredits> {
        self.credits.clone()
    }

    fn credits_capability(&self) -> CreditsCapability {
        if self.credits.is_some() {
            CreditsCapability::Available
        } else {
            CreditsCapability::Unavailable
        }
    }
}

enum MockState {
    Events(std::vec::IntoIter<MockEvent>),
    Done,
}

fn build_events(
    script: &TurnScript,
    request: &harness_core::api::CompletionRequest,
) -> Vec<MockEvent> {
    let mut message = AssistantMessage::pending(
        request.model.api_format.clone(),
        request.model.id.provider.clone(),
        request.model.id.model.clone(),
        request.thinking_level,
    );
    let mut out = vec![MockEvent::Provider(ProviderEvent::Start {
        partial: Arc::new(message.clone()),
    })];
    let mut index = 0u32;

    if !script.thinking.is_empty() {
        message
            .content
            .push(Content::Thinking(ThinkingContent::default()));
        out.push(MockEvent::Provider(ProviderEvent::BlockStart {
            index,
            kind: harness_core::api::BlockKind::Thinking,
            partial: Arc::new(message.clone()),
        }));
        let mut accumulated = String::new();
        for chunk in &script.thinking {
            accumulated.push_str(chunk);
            message.content[index as usize] =
                Content::Thinking(ThinkingContent::new(accumulated.clone()));
            out.push(MockEvent::Provider(ProviderEvent::BlockDelta {
                index,
                kind: harness_core::api::BlockKind::Thinking,
                delta: chunk.clone(),
                partial: Arc::new(message.clone()),
            }));
        }
        out.push(MockEvent::Provider(ProviderEvent::BlockEnd {
            index,
            kind: harness_core::api::BlockKind::Thinking,
            content: accumulated,
            partial: Arc::new(message.clone()),
        }));
        index += 1;
    }

    if !script.text.is_empty() {
        message.content.push(Content::text(""));
        out.push(MockEvent::Provider(ProviderEvent::BlockStart {
            index,
            kind: harness_core::api::BlockKind::Text,
            partial: Arc::new(message.clone()),
        }));
        let mut accumulated = String::new();
        for chunk in &script.text {
            accumulated.push_str(chunk);
            message.content[index as usize] = Content::text(accumulated.clone());
            out.push(MockEvent::Provider(ProviderEvent::BlockDelta {
                index,
                kind: harness_core::api::BlockKind::Text,
                delta: chunk.clone(),
                partial: Arc::new(message.clone()),
            }));
        }
        out.push(MockEvent::Provider(ProviderEvent::BlockEnd {
            index,
            kind: harness_core::api::BlockKind::Text,
            content: accumulated,
            partial: Arc::new(message.clone()),
        }));
        index += 1;
    }

    for call in &script.tool_calls {
        message.content.push(Content::ToolCall(call.clone()));
        out.push(MockEvent::Provider(ProviderEvent::BlockStart {
            index,
            kind: harness_core::api::BlockKind::ToolCall,
            partial: Arc::new(message.clone()),
        }));
        out.push(MockEvent::Provider(ProviderEvent::ToolCallEnd {
            index,
            tool_call: call.clone(),
            partial: Arc::new(message.clone()),
        }));
        index += 1;
    }

    message.usage = script.usage;
    message.stop_reason = script.stop_reason;

    if script.hang {
        out.push(MockEvent::Hang);
    } else {
        out.push(MockEvent::Provider(ProviderEvent::Done {
            message: Arc::new(message),
        }));
    }
    out
}

/// Extension wrapper that registers a [`MockProvider`].
pub struct MockProviderExtension {
    provider: Arc<MockProvider>,
}

impl MockProviderExtension {
    /// Wraps a provider.
    #[must_use]
    pub fn new(provider: Arc<MockProvider>) -> Arc<Self> {
        Arc::new(Self { provider })
    }
}

#[async_trait]
impl HarnessExtension for MockProviderExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("mock-provider", "Mock Provider", "0.1.0", "test provider")
            .with_capability(harness_core::api::CapabilityKind::Provider)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_provider(self.provider.clone())
    }
}

// ------------------------------------------------------------------ tools

/// Behaviour of a [`TestTool`].
pub enum ToolBehavior {
    /// Returns a fixed text result.
    Text(String),
    /// Returns an error result.
    Error(String),
    /// Sleeps, then returns text.
    Sleep(Duration, String),
    /// Emits update callbacks, then returns text.
    Updates(Vec<String>),
    /// Panics.
    Panic,
    /// Returns a terminating result.
    Terminate(String),
    /// Echoes the arguments as text.
    Echo,
}

/// A configurable tool.
pub struct TestTool {
    /// Tool name.
    pub name: String,
    /// Execution-mode override.
    pub mode: Option<ToolExecutionMode>,
    /// Behaviour.
    pub behavior: ToolBehavior,
}

impl TestTool {
    /// A tool that returns text.
    #[must_use]
    pub fn text(name: &str, text: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            mode: None,
            behavior: ToolBehavior::Text(text.into()),
        })
    }

    /// A tool with the given behaviour.
    #[must_use]
    pub fn with(name: &str, behavior: ToolBehavior) -> Arc<Self> {
        Arc::new(Self {
            name: name.into(),
            mode: None,
            behavior,
        })
    }

    /// Forces an execution mode.
    #[must_use]
    pub fn sequential(self: Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            name: self.name.clone(),
            mode: Some(ToolExecutionMode::Sequential),
            behavior: match &self.behavior {
                ToolBehavior::Text(t) => ToolBehavior::Text(t.clone()),
                ToolBehavior::Error(t) => ToolBehavior::Error(t.clone()),
                ToolBehavior::Sleep(d, t) => ToolBehavior::Sleep(*d, t.clone()),
                ToolBehavior::Updates(u) => ToolBehavior::Updates(u.clone()),
                ToolBehavior::Panic => ToolBehavior::Panic,
                ToolBehavior::Terminate(t) => ToolBehavior::Terminate(t.clone()),
                ToolBehavior::Echo => ToolBehavior::Echo,
            },
        })
    }
}

#[async_trait]
impl harness_core::api::Tool for TestTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: self.name.clone(),
            label: self.name.clone(),
            description: format!("test tool {}", self.name),
            parameters: json!({
                "type": "object",
                "properties": { "value": { "type": "string" } }
            }),
            execution_mode: self.mode,
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        match &self.behavior {
            ToolBehavior::Text(text) => ToolResult::text(text.clone()),
            ToolBehavior::Error(text) => ToolResult::error(text.clone()),
            ToolBehavior::Sleep(duration, text) => {
                tokio::time::sleep(*duration).await;
                ToolResult::text(text.clone())
            }
            ToolBehavior::Updates(updates) => {
                for update in updates {
                    ctx.on_update.send(ToolResult::text(update.clone()));
                }
                ToolResult::text("final")
            }
            ToolBehavior::Panic => panic!("tool exploded"),
            ToolBehavior::Terminate(text) => {
                let mut result = ToolResult::text(text.clone());
                result.terminate = true;
                result
            }
            ToolBehavior::Echo => ToolResult::text(ctx.args.to_string()),
        }
    }
}

/// A tool that sleeps, then returns text.
#[must_use]
pub fn sleeper(name: &str, duration: Duration, text: &str) -> Arc<TestTool> {
    TestTool::with(name, ToolBehavior::Sleep(duration, text.to_string()))
}

/// A tool that returns an error result.
#[must_use]
pub fn failing_tool(name: &str, text: &str) -> Arc<TestTool> {
    TestTool::with(name, ToolBehavior::Error(text.to_string()))
}

/// A tool that panics.
#[must_use]
pub fn panicking(name: &str) -> Arc<TestTool> {
    TestTool::with(name, ToolBehavior::Panic)
}

/// A tool whose result asks the run to stop.
#[must_use]
pub fn terminating(name: &str, text: &str) -> Arc<TestTool> {
    TestTool::with(name, ToolBehavior::Terminate(text.to_string()))
}

/// A tool that streams partial results.
#[must_use]
pub fn streaming_tool(name: &str, updates: &[&str]) -> Arc<TestTool> {
    TestTool::with(
        name,
        ToolBehavior::Updates(updates.iter().map(|u| (*u).to_string()).collect()),
    )
}

/// A tool call with object arguments.
#[must_use]
pub fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall::new(id, name, args)
}

/// A simple tool call with empty arguments.
#[must_use]
pub fn simple_call(id: &str, name: &str) -> ToolCall {
    ToolCall::new(id, name, json!({}))
}

// ---------------------------------------------------------------- events

/// Background collector for a subscription.
#[derive(Clone)]
pub struct EventLog {
    events: Arc<Mutex<Vec<HarnessEvent>>>,
}

impl EventLog {
    /// Starts collecting from a subscription.
    #[must_use]
    pub fn spawn(mut subscription: Subscription) -> Self {
        let log = Self {
            events: Arc::new(Mutex::new(Vec::new())),
        };
        let events = log.events.clone();
        tokio::spawn(async move {
            while let Some(envelope) = subscription.recv().await {
                events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(envelope.event);
            }
        });
        log
    }

    /// A copy of the collected events.
    #[must_use]
    pub fn events(&self) -> Vec<HarnessEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Collected agent events.
    #[must_use]
    pub fn agent_events(&self) -> Vec<AgentEvent> {
        self.events()
            .into_iter()
            .filter_map(|event| match event {
                HarnessEvent::Agent(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    /// Waits until a run finished, then returns every collected event.
    pub async fn wait_for_agent_end(&self) -> Vec<HarnessEvent> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let events = self.events();
            if events
                .iter()
                .any(|event| matches!(event, HarnessEvent::Agent(AgentEvent::AgentEnd { .. })))
            {
                return events;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "run did not finish within the timeout; collected {} events",
                events.len()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// Names of the agent events, for order assertions.
#[must_use]
pub fn event_names(events: &[HarnessEvent]) -> Vec<String> {
    let mut names = Vec::new();
    for event in events {
        if let HarnessEvent::Agent(event) = event {
            names.push(agent_event_name(event));
        }
    }
    names
}

/// Name of one agent event.
#[must_use]
pub fn agent_event_name(event: &AgentEvent) -> String {
    match event {
        AgentEvent::AgentStart { .. } => "agent_start".into(),
        AgentEvent::AgentEnd { .. } => "agent_end".into(),
        AgentEvent::TurnStart { .. } => "turn_start".into(),
        AgentEvent::TurnEnd { .. } => "turn_end".into(),
        AgentEvent::MessageStart { message } => format!("message_start:{}", message.role()),
        AgentEvent::MessageUpdate { .. } => "message_update".into(),
        AgentEvent::MessageEnd { message } => format!("message_end:{}", message.role()),
        AgentEvent::ToolExecutionStart { tool_name, .. } => {
            format!("tool_start:{tool_name}")
        }
        AgentEvent::ToolExecutionUpdate { tool_name, .. } => {
            format!("tool_update:{tool_name}")
        }
        AgentEvent::ToolExecutionEnd { tool_name, .. } => format!("tool_end:{tool_name}"),
        AgentEvent::CompactionStart { .. } => "compaction_start".into(),
        AgentEvent::CompactionEnd { .. } => "compaction_end".into(),
        AgentEvent::CompactionFailed { .. } => "compaction_failed".into(),
    }
}

/// Event names with consecutive duplicates collapsed.
///
/// Streaming emits one `message_update` per delta; order assertions care about
/// the position of the update phase, not how many deltas the script produced.
#[must_use]
pub fn collapsed_event_names(events: &[HarnessEvent]) -> Vec<String> {
    let mut collapsed: Vec<String> = Vec::new();
    for name in event_names(events) {
        if collapsed.last() == Some(&name) {
            continue;
        }
        collapsed.push(name);
    }
    collapsed
}

/// Assistant messages of a transcript.
#[must_use]
pub fn assistants(messages: &[Message]) -> Vec<&AssistantMessage> {
    messages.iter().filter_map(Message::as_assistant).collect()
}

/// Waits until the snapshot reports the given predicate, with a timeout.
pub async fn wait_until(
    api: &dyn harness_core::api::FrontendApi,
    timeout: Duration,
    predicate: impl Fn(&harness_core::api::AgentSnapshot) -> bool,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate(&api.snapshot()) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached; snapshot: {:?}",
            api.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

// --------------------------------------------------------------- fixtures

use harness_core::api::FrontendApi;
use harness_core::{AgentHandle, Harness, HarnessConfig};

/// A built harness wired to a mock provider, with an event log attached.
pub struct TestHarness {
    /// Harness under test.
    pub harness: Harness,
    /// Frontend-facing handle.
    pub handle: AgentHandle,
    /// Scripted provider.
    pub provider: Arc<MockProvider>,
    /// Collected events.
    pub log: EventLog,
}

impl TestHarness {
    /// Every event collected for the last run, after it finished.
    pub async fn finish(&self) -> Vec<HarnessEvent> {
        self.handle.wait_for_idle().await;
        self.log.wait_for_agent_end().await
    }

    /// Starts a prompt and returns the run id.
    pub async fn prompt(&self, text: &str) -> harness_core::api::RunId {
        self.handle.prompt(text.to_string()).await.expect("prompt")
    }

    /// Assistant messages of the current transcript.
    #[must_use]
    pub fn assistant_messages(&self) -> Vec<AssistantMessage> {
        self.harness
            .snapshot()
            .messages
            .iter()
            .filter_map(Message::as_assistant)
            .cloned()
            .collect()
    }
}

/// Builds a harness with a mock provider serving `scripts`.
pub async fn start(
    scripts: Vec<TurnScript>,
    configure: impl FnOnce(&mut HarnessConfig),
) -> TestHarness {
    let provider = MockProvider::new(scripts);
    let mut config = HarnessConfig::default();
    configure(&mut config);
    let extension: Arc<dyn HarnessExtension> = MockProviderExtension::new(provider.clone());
    let harness = Harness::builder(config)
        .extension(extension)
        .build()
        .await
        .expect("harness builds");
    let log = EventLog::spawn(harness.subscribe());
    let handle = harness.handle();
    TestHarness {
        harness,
        handle,
        provider,
        log,
    }
}

/// Builds a harness with the default configuration.
pub async fn start_default(scripts: Vec<TurnScript>) -> TestHarness {
    start(scripts, |_| {}).await
}
