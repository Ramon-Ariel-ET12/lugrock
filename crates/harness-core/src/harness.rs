//! Harness facade: builds the runtime, runs frontends, and exposes the public
//! command surface.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    AccountCredits, AgentHooks, AgentSnapshot, CreditsCapability, ExtensionConfig, ExtensionError,
    ExtensionState, Frontend, FrontendApi, FrontendError, HarnessError, HarnessExtension, Message,
    ModelId, ModelInfo, QueueMode, RunId, Subscription, ThinkingLevel, Tool, ToolExecutionMode,
};
use tokio_util::sync::CancellationToken;

use crate::agent_loop::{Agent, RuntimeSettings};
use crate::event_bus::EventBus;
use crate::extension::{ExtensionHost, Registrar};
use crate::registry::ProviderRegistry;
use crate::state::AgentState;

/// The default system prompt of a harness built without one.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful assistant.";

/// Configuration of one harness instance.
#[derive(Clone)]
pub struct HarnessConfig {
    /// Base system prompt.
    pub system_prompt: String,
    /// Requested reasoning level.
    pub thinking_level: ThinkingLevel,
    /// Executable tools.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Tool execution strategy.
    pub tool_execution: ToolExecutionMode,
    /// Steering drain mode.
    pub steering_mode: QueueMode,
    /// Follow-up drain mode.
    pub follow_up_mode: QueueMode,
    /// Output token cap sent to providers.
    pub max_output_tokens: Option<u32>,
    /// Session id forwarded to providers.
    pub session_id: Option<String>,
    /// Pipeline hooks.
    pub hooks: AgentHooks,
    /// Named prompt sections supplied by the composition layer, such as project
    /// instructions read from `AGENTS.md`. They are merged into the leading
    /// system message; the core does no file I/O, so where they come from is the
    /// composition layer's decision.
    pub prompt_sections: BTreeMap<String, String>,
    /// Per-extension configuration values.
    pub extension_configs: BTreeMap<String, ExtensionConfig>,
    /// Event channel capacity per subscriber.
    pub event_capacity: usize,
    /// Replay journal capacity.
    pub journal_capacity: usize,
}

impl std::fmt::Debug for HarnessConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessConfig")
            .field("system_prompt", &self.system_prompt)
            .field("thinking_level", &self.thinking_level)
            .field("tools", &self.tools.len())
            .field("tool_execution", &self.tool_execution)
            .field("steering_mode", &self.steering_mode)
            .field("follow_up_mode", &self.follow_up_mode)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("extension_configs", &self.extension_configs.keys())
            .finish_non_exhaustive()
    }
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            thinking_level: ThinkingLevel::Off,
            tools: Vec::new(),
            tool_execution: ToolExecutionMode::Parallel,
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::OneAtATime,
            max_output_tokens: None,
            session_id: None,
            hooks: AgentHooks::default(),
            prompt_sections: BTreeMap::new(),
            extension_configs: BTreeMap::new(),
            event_capacity: 256,
            journal_capacity: 4096,
        }
    }
}

/// Builds a harness from a configuration and a list of extensions.
pub struct HarnessBuilder {
    config: HarnessConfig,
    extensions: Vec<Arc<dyn HarnessExtension>>,
}

impl HarnessBuilder {
    /// Creates a builder.
    #[must_use]
    pub fn new(config: HarnessConfig) -> Self {
        Self {
            config,
            extensions: Vec::new(),
        }
    }

    /// Adds one extension, in initialization order.
    #[must_use]
    pub fn extension(mut self, extension: Arc<dyn HarnessExtension>) -> Self {
        self.extensions.push(extension);
        self
    }

    /// Adds extensions in one call.
    #[must_use]
    pub fn extensions(mut self, extensions: Vec<Arc<dyn HarnessExtension>>) -> Self {
        self.extensions.extend(extensions);
        self
    }

    /// Sets the configuration of one extension.
    #[must_use]
    pub fn extension_config(mut self, extension_id: &str, config: ExtensionConfig) -> Self {
        self.config
            .extension_configs
            .insert(extension_id.to_string(), config);
        self
    }

    /// Builds the harness and runs the extension lifecycle.
    ///
    /// A failing extension never fails the build: it is marked `Failed` and the
    /// harness comes up without it, exactly as the extension contract promises.
    pub async fn build(self) -> Result<Harness, HarnessError> {
        let registry = Arc::new(ProviderRegistry::new());
        let bus = Arc::new(EventBus::new(self.config.journal_capacity));
        let registrar = Arc::new(Registrar::new(registry.clone()));
        let cancel = CancellationToken::new();
        let extensions = Arc::new(ExtensionHost::new(
            self.extensions,
            registry.clone(),
            registrar,
            bus.clone(),
            cancel.clone(),
            self.config.extension_configs.clone(),
        ));

        let settings = RuntimeSettings {
            tool_execution: self.config.tool_execution,
            max_output_tokens: self.config.max_output_tokens,
            session_id: self.config.session_id.clone(),
            event_capacity: self.config.event_capacity,
            journal_capacity: self.config.journal_capacity,
        };
        // Extensions register tools during initialize, so start them before the
        // state is built: the leading system message then declares the full set
        // instead of announcing it as a delta on the first request.
        extensions.start().await;
        let tools = merged_tools(&self.config.tools, &extensions.tools());

        let mut state = AgentState::new(
            self.config.system_prompt.clone(),
            tools.clone(),
            self.config.thinking_level,
        );
        for (name, text) in &self.config.prompt_sections {
            state.set_prompt_section(name.clone(), text.clone());
        }
        let agent = Agent::new(
            state,
            bus,
            registry.clone(),
            extensions.clone(),
            self.config.hooks.clone(),
            settings,
            self.config.steering_mode,
            self.config.follow_up_mode,
        );

        if let Some(model) = registry.default_model().await {
            tracing::info!(
                provider = %model.id.provider,
                model = %model.id.model,
                cost_class = ?model.cost_class,
                "default model selected"
            );
            agent.set_model(model);
        } else {
            tracing::warn!("no provider registered a model; the harness starts without a model");
        }

        let inner = Arc::new(Inner {
            agent,
            registry,
            extensions,
            base_tools: self.config.tools,
            cancel,
        });
        refresh_credits(&inner).await;
        Ok(Harness { inner })
    }
}

struct Inner {
    agent: Arc<Agent>,
    registry: Arc<ProviderRegistry>,
    extensions: Arc<ExtensionHost>,
    /// Tools supplied by the composition layer, kept across reloads.
    base_tools: Vec<Arc<dyn Tool>>,
    cancel: CancellationToken,
}

/// Composition tools first, then extension tools, deduplicated by name.
///
/// Registration already rejects a duplicate name between extensions; a
/// composition tool and an extension tool can still collide, and there the
/// composition layer wins because it is the more specific choice.
fn merged_tools(base: &[Arc<dyn Tool>], extensions: &[Arc<dyn Tool>]) -> Vec<Arc<dyn Tool>> {
    let mut tools = base.to_vec();
    for tool in extensions {
        let name = tool.descriptor().name;
        if tools
            .iter()
            .any(|existing| existing.descriptor().name == name)
        {
            continue;
        }
        tools.push(tool.clone());
    }
    tools
}

/// A running harness: the runtime plus its extensions.
#[derive(Clone)]
pub struct Harness {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("snapshot", &self.inner.agent.snapshot())
            .field("extensions", &self.inner.extensions.states())
            .finish_non_exhaustive()
    }
}

impl Harness {
    /// Starts building a harness.
    #[must_use]
    pub fn builder(config: HarnessConfig) -> HarnessBuilder {
        HarnessBuilder::new(config)
    }

    /// Starts building with the default configuration.
    #[must_use]
    pub fn builder_default() -> HarnessBuilder {
        HarnessBuilder::new(HarnessConfig::default())
    }

    /// A frontend-facing handle.
    #[must_use]
    pub fn handle(&self) -> AgentHandle {
        AgentHandle {
            inner: self.inner.clone(),
        }
    }

    /// The runtime, for tests and for composition code that needs internals.
    #[must_use]
    pub fn agent(&self) -> &Arc<Agent> {
        &self.inner.agent
    }

    /// Current state snapshot.
    #[must_use]
    pub fn snapshot(&self) -> AgentSnapshot {
        self.inner.agent.snapshot()
    }

    /// Subscribes to future events.
    #[must_use]
    pub fn subscribe(&self) -> Subscription {
        self.inner.agent.subscribe()
    }

    /// Subscribes to future events and replays the journal.
    #[must_use]
    pub fn subscribe_with_replay(&self) -> Subscription {
        self.inner.agent.subscribe_with_replay()
    }

    /// Lifecycle state of every extension.
    #[must_use]
    pub fn extensions(&self) -> Vec<ExtensionState> {
        self.inner.extensions.states()
    }

    /// Registered frontends.
    #[must_use]
    pub fn frontends(&self) -> Vec<Arc<dyn Frontend>> {
        self.inner.extensions.registrar().frontends()
    }

    /// Provider registry, for composition-layer inspection.
    #[must_use]
    pub fn registry(&self) -> &Arc<ProviderRegistry> {
        &self.inner.registry
    }

    /// Token that stops frontends and extensions.
    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.inner.cancel.clone()
    }

    /// Every model every registered provider offers.
    pub async fn models(&self) -> Vec<ModelInfo> {
        self.inner.registry.models().await
    }

    /// Selects a model by id.
    pub async fn set_model(&self, id: ModelId) -> Result<ModelInfo, HarnessError> {
        set_model(&self.inner, id).await
    }

    /// Selects the provider-chosen default model.
    pub async fn select_default_model(&self) -> Option<ModelInfo> {
        let model = self.inner.registry.default_model().await?;
        self.inner.agent.set_model(model.clone());
        refresh_credits(&self.inner).await;
        Some(model)
    }

    /// Runs every registered frontend until it returns.
    ///
    /// With no frontend registered this returns immediately, which is how the
    /// harness runs without any user interface at all.
    pub async fn run(&self) -> Result<(), HarnessError> {
        let frontends = self.frontends();
        if frontends.is_empty() {
            tracing::debug!("no frontend registered; nothing to run");
            return Ok(());
        }
        let api: Arc<dyn FrontendApi> = Arc::new(self.handle());
        let cancel = self.inner.cancel.clone();
        let mut handles = Vec::with_capacity(frontends.len());
        for frontend in frontends {
            let api = api.clone();
            let cancel = cancel.clone();
            handles.push(tokio::spawn(async move { frontend.run(api, cancel).await }));
        }

        let mut first_error: Option<FrontendError> = None;
        for handle in handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    first_error.get_or_insert(error);
                }
                Err(join_error) => {
                    first_error.get_or_insert(FrontendError::Other(format!(
                        "frontend task failed: {join_error}"
                    )));
                }
            }
        }
        match first_error {
            Some(error) => Err(HarnessError::Frontend(error)),
            None => Ok(()),
        }
    }

    /// Re-runs the extension lifecycle: shutdown, unload, initialize, register.
    ///
    /// Use it to pick up a changed catalog, new credentials, or a rebuilt
    /// extension registration. Refused while a run is active.
    pub async fn reload_extensions(&self) -> Result<harness_api::ReloadReport, HarnessError> {
        reload_extensions(&self.inner).await
    }

    /// Stops frontends and shuts extensions down in reverse order.
    pub async fn shutdown(&self) {
        self.inner.cancel.cancel();
        self.inner.extensions.shutdown().await;
    }

    /// Convenience: start a prompt through the handle.
    pub async fn prompt(&self, text: impl Into<String>) -> Result<RunId, HarnessError> {
        self.handle().prompt(text.into()).await
    }

    /// Convenience: cancel the active run.
    pub fn abort(&self) {
        self.inner.agent.abort();
    }

    /// Convenience: wait until the active run settles.
    pub async fn wait_for_idle(&self) {
        self.inner.agent.wait_for_idle().await;
    }
}

/// Re-applies the tool set after the extensions were reloaded.
///
/// The state diffs the new set against what the transcript declared, so the next
/// request carries a delta system message; nothing is wasted when the set is
/// unchanged.
fn refresh_tools(inner: &Arc<Inner>) {
    let tools = merged_tools(&inner.base_tools, &inner.extensions.tools());
    let names = tools
        .iter()
        .map(|tool| tool.descriptor().name)
        .collect::<Vec<_>>();
    inner.agent.set_tools(tools);
    tracing::info!(tools = ?names, "tool set after reload");
}

/// Re-runs the extension lifecycle and re-resolves the model.
///
/// Refused while a run is active: swapping providers mid-stream would break the
/// request in flight. The transcript survives; the selected model id survives
/// when the fresh catalog still offers it.
async fn reload_extensions(inner: &Arc<Inner>) -> Result<harness_api::ReloadReport, HarnessError> {
    if inner.agent.is_running() {
        return Err(HarnessError::AlreadyRunning);
    }
    let started = std::time::Instant::now();
    let previous = inner.agent.snapshot().model;

    inner.extensions.reload().await;
    refresh_tools(inner);

    let model = match previous {
        Some(previous) => match inner.registry.find_model(&previous.id).await {
            Some((_, model)) => Some(model),
            // The provider stopped offering it; its own default is the only
            // safe replacement (the provider applies its cost policy there).
            None => inner.registry.default_model().await,
        },
        None => inner.registry.default_model().await,
    };
    match &model {
        Some(model) => inner.agent.set_model(model.clone()),
        None => inner.agent.clear_model(),
    }
    refresh_credits(inner).await;

    let report = harness_api::ReloadReport {
        extensions: inner.extensions.states(),
        models: inner.registry.models().await,
        tools: inner.agent.snapshot().tools,
        model,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    };
    tracing::info!(
        active = report.active_count(),
        failed = report.failures().len(),
        models = report.models.len(),
        tools = report.tools.len(),
        model = report
            .model
            .as_ref()
            .map_or_else(|| "none".to_string(), |model| model.id.to_string()),
        duration_ms = report.duration_ms,
        "extensions reloaded"
    );
    if let Some(model) = &report.model {
        tracing::info!(model = %model.id, cost_class = ?model.cost_class, "model after reload");
    }
    Ok(report)
}

async fn set_model(inner: &Arc<Inner>, id: ModelId) -> Result<ModelInfo, HarnessError> {
    let Some((_, model)) = inner.registry.find_model(&id).await else {
        return Err(HarnessError::UnknownModel(id));
    };
    inner.agent.set_model(model.clone());
    refresh_credits(inner).await;
    Ok(model)
}

async fn refresh_credits(inner: &Arc<Inner>) {
    let Some(model) = inner.agent.snapshot().model else {
        return;
    };
    let Some(provider) = inner.registry.provider(model.id.provider.as_str()) else {
        return;
    };
    if provider.credits_capability() == CreditsCapability::Available {
        let credits = provider.account_credits(CancellationToken::new()).await;
        inner.agent.set_credits(credits);
    }
}

/// Frontend-facing handle over one harness.
#[derive(Clone)]
pub struct AgentHandle {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AgentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHandle")
            .field("snapshot", &self.inner.agent.snapshot())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl FrontendApi for AgentHandle {
    fn snapshot(&self) -> AgentSnapshot {
        self.inner.agent.snapshot()
    }

    fn subscribe(&self) -> Subscription {
        self.inner.agent.subscribe()
    }

    fn subscribe_with_replay(&self) -> Subscription {
        self.inner.agent.subscribe_with_replay()
    }

    async fn prompt(&self, text: String) -> Result<RunId, HarnessError> {
        self.inner.agent.start_prompt(text)
    }

    async fn continue_run(&self) -> Result<RunId, HarnessError> {
        self.inner.agent.start_continue()
    }

    /// Queues a steering message.
    ///
    /// Queueing is allowed while idle, matching Pi: the message is held and
    /// injected at the next run's initial steering poll.
    fn steer(&self, text: String) -> Result<(), HarnessError> {
        if text.trim().is_empty() {
            return Err(HarnessError::Message("empty steering message".into()));
        }
        self.inner.agent.steer(Message::user_text(text));
        Ok(())
    }

    fn follow_up(&self, text: String) {
        self.inner.agent.follow_up(Message::user_text(text));
    }

    fn abort(&self) {
        self.inner.agent.abort();
    }

    async fn wait_for_idle(&self) {
        self.inner.agent.wait_for_idle().await;
    }

    fn clear_steering_queue(&self) {
        self.inner.agent.clear_steering_queue();
    }

    fn clear_follow_up_queue(&self) {
        self.inner.agent.clear_follow_up_queue();
    }

    fn clear_all_queues(&self) {
        self.inner.agent.clear_all_queues();
    }

    fn set_steering_mode(&self, mode: QueueMode) {
        self.inner.agent.set_steering_mode(mode);
    }

    fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner.agent.set_follow_up_mode(mode);
    }

    async fn set_model(&self, id: ModelId) -> Result<ModelInfo, HarnessError> {
        set_model(&self.inner, id).await
    }

    async fn models(&self) -> Vec<ModelInfo> {
        self.inner.registry.models().await
    }

    fn providers(&self) -> Vec<harness_api::ProviderMetadata> {
        self.inner.registry.metadata()
    }

    async fn reload_extensions(&self) -> Result<harness_api::ReloadReport, HarnessError> {
        reload_extensions(&self.inner).await
    }

    fn set_thinking_level(&self, level: ThinkingLevel) {
        self.inner.agent.set_thinking_level(level);
    }

    async fn credits(&self) -> Option<AccountCredits> {
        refresh_credits(&self.inner).await;
        self.inner.agent.snapshot().credits
    }

    fn extension_states(&self) -> Vec<ExtensionState> {
        self.inner.extensions.states()
    }
}

impl Harness {
    /// Extension registration error of a specific extension, if it failed.
    #[must_use]
    pub fn extension_error(&self, extension_id: &str) -> Option<ExtensionError> {
        self.inner
            .extensions
            .states()
            .into_iter()
            .find(|state| state.id == extension_id)
            .and_then(|state| state.error)
            .map(ExtensionError::Other)
    }
}
