//! The extension contract: manifests, lifecycle, capabilities, and the
//! frontend-facing API surface.
//!
//! Extensions depend on this crate only. The harness imports no extension, and
//! an extension never receives a handle to runtime internals: it gets an
//! [`ExtensionContext`] for registration, or a [`FrontendApi`] for consuming
//! state and issuing commands.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::catalog::{CatalogRefreshReport, ModelCatalog};
use crate::error::HarnessError;
use crate::events::{AgentSnapshot, ExtensionEventKind, Subscription};
use crate::ids::RunId;
use crate::model::ModelId;
use crate::model::ModelInfo;
use crate::provider::Provider;
use crate::thinking::ThinkingLevel;
use crate::tools::{QueueMode, Tool};
use crate::usage::AccountCredits;

/// Kinds of capability an extension can contribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CapabilityKind {
    /// A model provider.
    Provider,
    /// A user interface that drives the runtime.
    Frontend,
    /// Tools callable by the model.
    Tools,
    /// Skill packages the model or the user can activate.
    Skills,
    /// Slash commands a frontend can run.
    Commands,
    /// Tool-call policies: the mandatory security gateway every tool call
    /// passes before it executes.
    Policy,
    /// Named operating profiles an interface can show and switch.
    Modes,
    /// Persistence backends (reserved).
    Storage,
    /// Context providers (reserved).
    Context,
    /// Request/response middleware (reserved).
    Middleware,
    /// Tracing/metrics exporters (reserved).
    Observability,
}

impl fmt::Display for CapabilityKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Provider => "provider",
            Self::Frontend => "frontend",
            Self::Tools => "tools",
            Self::Skills => "skills",
            Self::Commands => "commands",
            Self::Policy => "policy",
            Self::Modes => "modes",
            Self::Storage => "storage",
            Self::Context => "context",
            Self::Middleware => "middleware",
            Self::Observability => "observability",
        };
        f.write_str(name)
    }
}

/// Supplies named prompt sections that must stay current across a reload.
///
/// [`crate::FrontendApi::reload_extensions`] re-runs the extension lifecycle; a
/// provider lets the composition layer refresh the parts of the prompt it owns
/// (project instructions, for example) at the same moment, instead of asking the
/// user to restart. Sections are named, so a provider can add, replace and drop
/// them without touching the user's system prompt.
pub trait PromptSectionProvider: Send + Sync {
    /// The sections to apply now. A section absent from the map is removed.
    fn sections(&self) -> BTreeMap<String, String>;

    /// Re-targets the provider at `root`, the workspace the runtime just moved
    /// into (a resumed session whose directory is not the process's).
    ///
    /// The default does nothing, which is right for a provider that has no
    /// directory: its sections are equally valid everywhere.
    fn set_root(&self, _root: &std::path::Path) {}
}

/// What an extension declares about itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    /// Unique extension id, for example `"my-provider"`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Extension version.
    pub version: String,
    /// One-line description.
    pub description: String,
    /// Capabilities this extension intends to register.
    pub capabilities: Vec<CapabilityKind>,
    /// Free-form metadata for interfaces.
    #[serde(default)]
    pub metadata: BTreeMap<String, Value>,
}

impl ExtensionManifest {
    /// Creates a manifest.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            description: description.into(),
            capabilities: Vec::new(),
            metadata: BTreeMap::new(),
        }
    }

    /// Declares one capability kind.
    #[must_use]
    pub fn with_capability(mut self, kind: CapabilityKind) -> Self {
        self.capabilities.push(kind);
        self
    }
}

/// Lifecycle stage of an extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionStage {
    /// Announced by the composition layer, not yet loaded.
    Discovered,
    /// Being loaded.
    Loading,
    /// `initialize()` is running.
    Initializing,
    /// Initialized and capabilities registered.
    Registered,
    /// Active and usable.
    Active,
    /// `shutdown()` is running.
    ShuttingDown,
    /// Unloaded cleanly.
    Unloaded,
    /// Failed; the harness kept running without it.
    Failed,
}

impl ExtensionStage {
    /// The event kind that announces this stage.
    #[must_use]
    pub fn event_kind(self) -> ExtensionEventKind {
        match self {
            Self::Discovered => ExtensionEventKind::Discovered,
            Self::Loading => ExtensionEventKind::Loading,
            Self::Initializing => ExtensionEventKind::Initializing,
            Self::Registered => ExtensionEventKind::Registered,
            Self::Active => ExtensionEventKind::Active,
            Self::ShuttingDown => ExtensionEventKind::ShuttingDown,
            Self::Unloaded => ExtensionEventKind::Unloaded,
            Self::Failed => ExtensionEventKind::Failed,
        }
    }

    /// True when the extension can contribute capabilities in this stage.
    #[must_use]
    pub fn is_usable(self) -> bool {
        matches!(self, Self::Registered | Self::Active)
    }
}

/// Observable lifecycle state of one extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionState {
    /// Manifest id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Version.
    pub version: String,
    /// Current stage.
    pub stage: ExtensionStage,
    /// Failure text, when `stage` is `Failed`.
    pub error: Option<String>,
}

/// Configuration handed to an extension by the composition layer.
///
/// Values are explicit and typed; an extension that needs environment
/// variables reads them itself and documents it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtensionConfig {
    values: BTreeMap<String, Value>,
}

impl ExtensionConfig {
    /// Wraps a map of configuration values.
    #[must_use]
    pub fn new(values: BTreeMap<String, Value>) -> Self {
        Self { values }
    }

    /// All values.
    #[must_use]
    pub fn values(&self) -> &BTreeMap<String, Value> {
        &self.values
    }

    /// A string value.
    #[must_use]
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.values.get(key).and_then(Value::as_str)
    }

    /// A boolean value.
    #[must_use]
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.values.get(key).and_then(Value::as_bool)
    }

    /// An unsigned integer value.
    #[must_use]
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.values.get(key).and_then(Value::as_u64)
    }
}

/// A capability an extension contributes.
///
/// The registry stores these; adding a category later means adding a variant
/// and a slot, never touching the agent loop.
#[derive(Clone)]
#[non_exhaustive]
pub enum Capability {
    /// A model provider.
    Provider(Arc<dyn Provider>),
    /// A user interface.
    Frontend(Arc<dyn Frontend>),
    /// A tool the model can call.
    Tool(Arc<dyn Tool>),
    /// Skill packages contributed by an extension.
    Skill(Arc<dyn crate::skills::SkillProvider>),
    /// A slash command.
    Command(Arc<dyn crate::commands::Command>),
    /// A tool-call policy, consulted for every tool invocation.
    Policy(Arc<dyn crate::policy::ToolPolicy>),
    /// Named operating profiles an interface can show and switch.
    Modes(Arc<dyn crate::modes::ModeSwitcher>),
}

impl fmt::Debug for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider(provider) => f
                .debug_tuple("Provider")
                .field(&provider.metadata().id)
                .finish(),
            Self::Frontend(frontend) => f
                .debug_tuple("Frontend")
                .field(&frontend.manifest().id)
                .finish(),
            Self::Tool(tool) => f
                .debug_tuple("Tool")
                .field(&tool.descriptor().name)
                .finish(),
            Self::Skill(provider) => f.debug_tuple("Skill").field(&provider.id()).finish(),
            Self::Command(command) => f
                .debug_tuple("Command")
                .field(&command.descriptor().name)
                .finish(),
            Self::Policy(policy) => f.debug_tuple("Policy").field(&policy.id()).finish(),
            Self::Modes(modes) => f.debug_tuple("Modes").field(&modes.id()).finish(),
        }
    }
}

impl Capability {
    /// Capability kind, for manifests and events.
    #[must_use]
    pub fn kind(&self) -> CapabilityKind {
        match self {
            Self::Provider(_) => CapabilityKind::Provider,
            Self::Frontend(_) => CapabilityKind::Frontend,
            Self::Tool(_) => CapabilityKind::Tools,
            Self::Skill(_) => CapabilityKind::Skills,
            Self::Command(_) => CapabilityKind::Commands,
            Self::Policy(_) => CapabilityKind::Policy,
            Self::Modes(_) => CapabilityKind::Modes,
        }
    }
}

/// Sink the runtime provides so an extension can register capabilities.
///
/// All methods are synchronous and attributed to the calling extension by the
/// runtime, which rejects duplicates and rolls back a failed extension.
pub trait ExtensionRegistrar: Send + Sync {
    /// Registers a model provider.
    fn register_provider(&self, provider: Arc<dyn Provider>) -> Result<(), ExtensionError>;
    /// Registers a frontend.
    fn register_frontend(&self, frontend: Arc<dyn Frontend>) -> Result<(), ExtensionError>;
    /// Registers a tool the model can call.
    ///
    /// Tool names share one namespace across extensions, so two extensions
    /// cannot contribute a tool with the same name. The default implementation
    /// rejects tools, so a registrar that only cares about providers does not
    /// have to mention them.
    fn register_tool(&self, tool: Arc<dyn Tool>) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration(format!(
            "this registrar does not accept tools (`{}`)",
            tool.descriptor().name
        )))
    }
    /// Registers a source of skill packages.
    ///
    /// Like [`Self::register_tool`], the default rejects so a registrar that
    /// only cares about providers does not have to mention skills.
    fn register_skill_provider(
        &self,
        provider: Arc<dyn crate::skills::SkillProvider>,
    ) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration(format!(
            "this registrar does not accept skills (`{}`)",
            provider.id()
        )))
    }
    /// Registers a slash command.
    ///
    /// Command names and aliases share one namespace; a clash fails the losing
    /// extension so two extensions cannot answer the same `/name`.
    fn register_command(
        &self,
        command: Arc<dyn crate::commands::Command>,
    ) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration(format!(
            "this registrar does not accept commands (`{}`)",
            command.descriptor().name
        )))
    }
    /// Registers a tool-call policy.
    ///
    /// Policies are additive: every registered policy evaluates every tool call
    /// and the strictest decision wins, so registering one never removes
    /// another. Their ids share one namespace.
    fn register_policy(
        &self,
        policy: Arc<dyn crate::policy::ToolPolicy>,
    ) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration(format!(
            "this registrar does not accept policies (`{}`)",
            policy.id()
        )))
    }
    /// Registers a source of modes.
    ///
    /// Defaults to rejecting, so a registrar that hosts only providers never
    /// has to mention modes.
    fn register_modes(
        &self,
        modes: Arc<dyn crate::modes::ModeSwitcher>,
    ) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration(format!(
            "this registrar does not accept modes (`{}`)",
            modes.id()
        )))
    }
    /// Registers any capability.
    fn register_capability(&self, capability: Capability) -> Result<(), ExtensionError>;
}

/// What an extension receives during `initialize`.
#[derive(Clone)]
pub struct ExtensionContext {
    /// Id of the extension this context belongs to.
    pub extension_id: String,
    /// Composition-supplied configuration.
    pub config: ExtensionConfig,
    /// Cancelled when the harness shuts down.
    pub cancel: CancellationToken,
    registrar: Arc<dyn ExtensionRegistrar>,
}

impl fmt::Debug for ExtensionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionContext")
            .field("extension_id", &self.extension_id)
            .field(
                "config_keys",
                &self.config.values().keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl ExtensionContext {
    /// Creates a context. Used by the runtime.
    #[must_use]
    pub fn new(
        extension_id: impl Into<String>,
        config: ExtensionConfig,
        cancel: CancellationToken,
        registrar: Arc<dyn ExtensionRegistrar>,
    ) -> Self {
        Self {
            extension_id: extension_id.into(),
            config,
            cancel,
            registrar,
        }
    }

    /// Registers a provider.
    pub fn register_provider(&self, provider: Arc<dyn Provider>) -> Result<(), ExtensionError> {
        self.registrar.register_provider(provider)
    }

    /// Registers a frontend.
    pub fn register_frontend(&self, frontend: Arc<dyn Frontend>) -> Result<(), ExtensionError> {
        self.registrar.register_frontend(frontend)
    }

    /// Registers a tool the model can call.
    pub fn register_tool(&self, tool: Arc<dyn Tool>) -> Result<(), ExtensionError> {
        self.registrar.register_tool(tool)
    }

    /// Registers a source of skill packages.
    pub fn register_skill_provider(
        &self,
        provider: Arc<dyn crate::skills::SkillProvider>,
    ) -> Result<(), ExtensionError> {
        self.registrar.register_skill_provider(provider)
    }

    /// Registers a slash command.
    pub fn register_command(
        &self,
        command: Arc<dyn crate::commands::Command>,
    ) -> Result<(), ExtensionError> {
        self.registrar.register_command(command)
    }

    /// Registers a tool-call policy.
    pub fn register_policy(
        &self,
        policy: Arc<dyn crate::policy::ToolPolicy>,
    ) -> Result<(), ExtensionError> {
        self.registrar.register_policy(policy)
    }

    /// Registers a source of modes an interface can show and switch.
    pub fn register_modes(
        &self,
        modes: Arc<dyn crate::modes::ModeSwitcher>,
    ) -> Result<(), ExtensionError> {
        self.registrar.register_modes(modes)
    }

    /// Registers any other capability.
    pub fn register_capability(&self, capability: Capability) -> Result<(), ExtensionError> {
        self.registrar.register_capability(capability)
    }
}

/// An extension: a package that contributes capabilities to the harness.
///
/// Initialization failures are contained: the harness marks the extension
/// `Failed`, rolls back its registrations and keeps running.
#[async_trait]
pub trait HarnessExtension: Send + Sync {
    /// What this extension is.
    fn manifest(&self) -> ExtensionManifest;

    /// Registers capabilities. Called once, in registration order.
    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError>;

    /// Releases resources. Called once, in reverse registration order.
    async fn shutdown(&self) -> Result<(), ExtensionError> {
        Ok(())
    }
}

/// What a frontend declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendManifest {
    /// Unique frontend id, for example `"my-frontend"`.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Interaction kinds this frontend can present.
    ///
    /// The runtime refuses a request whose kind no attached frontend declares,
    /// instead of waiting for an answer that cannot come. A frontend that
    /// declares nothing can still run: it just cannot be asked anything.
    #[serde(default)]
    pub interactions: Vec<crate::interaction::InteractionKind>,
}

impl FrontendManifest {
    /// A frontend that presents no interactions.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            interactions: Vec::new(),
        }
    }

    /// Declares one interaction kind.
    #[must_use]
    pub fn with_interaction(mut self, kind: crate::interaction::InteractionKind) -> Self {
        if !self.interactions.contains(&kind) {
            self.interactions.push(kind);
        }
        self
    }

    /// Declares several interaction kinds.
    #[must_use]
    pub fn with_interactions(
        mut self,
        kinds: impl IntoIterator<Item = crate::interaction::InteractionKind>,
    ) -> Self {
        for kind in kinds {
            if !self.interactions.contains(&kind) {
                self.interactions.push(kind);
            }
        }
        self
    }

    /// True when this frontend declared it can present `kind`.
    #[must_use]
    pub fn supports(&self, kind: crate::interaction::InteractionKind) -> bool {
        self.interactions.contains(&kind)
    }
}

/// A user interface driven by the harness public API.
#[async_trait]
pub trait Frontend: Send + Sync {
    /// What this frontend is.
    fn manifest(&self) -> FrontendManifest;

    /// Runs the interface until it exits or `cancel` fires.
    async fn run(
        &self,
        api: Arc<dyn FrontendApi>,
        cancel: CancellationToken,
    ) -> Result<(), FrontendError>;
}

/// The only surface a frontend has: snapshots, events, and public commands.
///
/// There is deliberately no accessor for runtime internals, no way to mutate
/// transcript state directly, and no handle to tasks or queues.
///
/// The interaction half comes from [`crate::interaction::InteractionHost`]: a
/// frontend answers the requests the runtime routes to it, and can also ask — a
/// frontend that opens a picker of its own uses the same contract instead of a
/// private dialog.
#[async_trait]
pub trait FrontendApi: crate::interaction::InteractionHost + CommandApi {
    /// Current state snapshot.
    fn snapshot(&self) -> AgentSnapshot;

    /// Subscribes to events emitted from now on.
    fn subscribe(&self) -> Subscription;

    /// Subscribes to events and replays every journalled event first, so a
    /// frontend started after extension initialization still sees it.
    fn subscribe_with_replay(&self) -> Subscription;

    /// Starts a run with a text prompt and returns immediately.
    async fn prompt(&self, text: String) -> Result<RunId, HarnessError>;

    /// Continues from the current transcript.
    async fn continue_run(&self) -> Result<RunId, HarnessError>;

    /// Queues a message injected after the current assistant turn.
    fn steer(&self, text: String) -> Result<(), HarnessError>;

    /// Queues a message processed after the agent would otherwise stop.
    fn follow_up(&self, text: String);

    /// Cancels the active run.
    fn abort(&self);

    /// Resolves when the active run and its listeners have settled.
    async fn wait_for_idle(&self);

    /// Removes queued steering messages.
    fn clear_steering_queue(&self);

    /// Removes queued follow-up messages.
    fn clear_follow_up_queue(&self);

    /// Removes both queues.
    fn clear_all_queues(&self);

    /// Sets the steering drain mode.
    fn set_steering_mode(&self, mode: QueueMode);

    /// Sets the follow-up drain mode.
    fn set_follow_up_mode(&self, mode: QueueMode);

    /// Selects a model by id, resolving it through the provider registry.
    async fn set_model(&self, id: ModelId) -> Result<ModelInfo, HarnessError>;

    /// Every model every registered provider offers.
    async fn models(&self) -> Vec<ModelInfo>;

    /// Every mode the attached extensions offer, in registration order.
    ///
    /// Defaults to none, so a runtime with no mode provider simply has no mode:
    /// the interface shows nothing and the key that would switch one does
    /// nothing, instead of inventing a mode of its own.
    fn modes(&self) -> Vec<crate::modes::ModeInfo> {
        Vec::new()
    }

    /// The mode currently in effect, when a provider reports one.
    fn active_mode(&self) -> Option<crate::modes::ModeInfo> {
        None
    }

    /// Switches the active mode by id.
    ///
    /// # Errors
    ///
    /// Fails when nothing offers modes or the id is unknown; the caller must
    /// treat a failure as "unchanged", never as "applied".
    async fn set_mode(&self, _id: &str) -> Result<crate::modes::ModeInfo, HarnessError> {
        Err(HarnessError::Message(
            "no extension offers modes in this runtime".to_string(),
        ))
    }

    /// The provider-agnostic model catalog snapshot.
    ///
    /// Synchronous on purpose: a frontend renders from the catalog the core
    /// already holds, and asks for [`FrontendApi::refresh_model_catalog`] when it
    /// wants the providers to publish a newer one. The snapshot carries each
    /// provider's freshness and last error, so stale data is never presented as
    /// current.
    fn model_catalog(&self) -> ModelCatalog {
        ModelCatalog::default()
    }

    /// Fetches the live catalog again, for one provider or all of them.
    ///
    /// A failed refresh keeps the previously published models and reports the
    /// failure; it never empties a catalog that was usable before.
    async fn refresh_model_catalog(
        &self,
        _provider: Option<String>,
    ) -> Result<CatalogRefreshReport, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot refresh the model catalog".to_string(),
        ))
    }

    /// Metadata of every registered provider, for interfaces that show a
    /// display name rather than the provider id.
    fn providers(&self) -> Vec<crate::provider::ProviderMetadata>;

    /// Re-runs the extension lifecycle: shutdown, unload, initialize,
    /// register.
    ///
    /// Reloading is refused while a run is active. The transcript is kept; the
    /// model is re-resolved from the fresh catalogs, staying on the same model
    /// id when it still exists and falling back to the provider's own default
    /// when it does not.
    async fn reload_extensions(&self) -> Result<ReloadReport, HarnessError>;

    /// Sets the requested reasoning level for future turns.
    fn set_thinking_level(&self, level: ThinkingLevel);

    /// Account credits of the active provider, when it reports them.
    async fn credits(&self) -> Option<AccountCredits>;

    /// Lifecycle state of every extension.
    fn extension_states(&self) -> Vec<ExtensionState>;

    /// Every discovered skill, with its activation state.
    fn skills(&self) -> Vec<crate::skills::SkillState> {
        Vec::new()
    }

    /// Problems discovery reported, for `/skills` and `--list-skills`.
    fn skill_diagnostics(&self) -> Vec<String> {
        Vec::new()
    }

    /// Activates a skill on behalf of the user and returns its instructions.
    ///
    /// The runtime honours `user-invocable` and the context budget. The
    /// instructions are returned rather than injected, so a frontend decides how
    /// they reach the model (the TUI submits them as the prompt).
    async fn activate_skill(
        &self,
        _name: &str,
        _arguments: &str,
    ) -> Result<crate::skills::SkillActivation, HarnessError> {
        Err(HarnessError::Skill(crate::skills::SkillError::Disabled))
    }

    /// Removes a skill from the active set.
    async fn deactivate_skill(
        &self,
        _name: &str,
    ) -> Result<crate::skills::SkillState, HarnessError> {
        Err(HarnessError::Skill(crate::skills::SkillError::Disabled))
    }

    /// Reads one resource file of a skill, refusing anything outside its root.
    fn read_skill_resource(
        &self,
        _name: &str,
        _path: &str,
    ) -> Result<crate::skills::SkillResource, HarnessError> {
        Err(HarnessError::Skill(crate::skills::SkillError::Disabled))
    }

    /// Re-scans the skill roots so an installation becomes visible.
    async fn rescan_skills(&self) -> Result<Vec<crate::skills::SkillState>, HarnessError> {
        Ok(Vec::new())
    }

    /// The skills marketplace, when the composition layer provided one.
    fn marketplace(&self) -> Option<crate::marketplace::SharedMarketplace> {
        None
    }

    /// Context pressure of the next request, when the model publishes a window.
    ///
    /// The figure is a local estimate of the projected transcript, not a
    /// cumulative token count: it is what the next request would send.
    fn context_budget(&self) -> Option<crate::compaction::ContextBudget> {
        None
    }

    /// The active compaction checkpoint, when older turns were summarized.
    fn compaction(&self) -> Option<crate::compaction::CompactionState> {
        None
    }

    /// Reclaims context space by summarizing the older part of the conversation.
    ///
    /// `focus` is optional guidance for the summary (`/compact focus on …`).
    /// Automatic and overflow compaction are configured by the composition layer;
    /// this entry point is the user's explicit request.
    async fn compact(
        &self,
        _focus: Option<String>,
    ) -> Result<crate::compaction::CompactionOutcome, HarnessError> {
        Err(HarnessError::Compaction(
            crate::compaction::CompactionError::Disabled,
        ))
    }

    /// Writes the session now, when a store is configured.
    async fn save_session(&self) -> Result<Option<std::path::PathBuf>, HarnessError> {
        Ok(None)
    }

    /// Every persisted session, newest activity first.
    ///
    /// Empty when the runtime has no session store. `in_use` is resolved by the
    /// runtime, because deciding whether a pid is alive probes the system.
    fn sessions(&self) -> Vec<crate::session::SessionSummary> {
        Vec::new()
    }

    /// The id of the session this runtime currently holds, when it has one.
    fn session_id(&self) -> Option<String> {
        None
    }

    /// The name of the session this runtime currently holds, when one was set.
    ///
    /// A name is a decision somebody made; a session that nobody named answers
    /// `None`, and an interface shows the transcript's title instead of an id.
    fn session_name(&self) -> Option<String> {
        None
    }

    /// Names the current session, or clears the name with a blank string.
    ///
    /// The name is recorded in the session's metadata, so `/resume` shows it
    /// without loading a transcript.
    async fn rename_session(
        &self,
        _name: &str,
    ) -> Result<crate::session::SessionSummary, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot rename a session".to_string(),
        ))
    }

    /// Resumes a persisted session in place.
    ///
    /// The runtime keeps the same process: it loads the transcript, moves the
    /// execution context to the session's own workspace, restores its model when
    /// that model is still offered, and continues writing to the same session
    /// file. It refuses while a run is active, when the session is held by
    /// another live process, and when its workspace no longer exists — it never
    /// silently redirects a session to a different directory.
    async fn resume_session(
        &self,
        id: &str,
    ) -> Result<crate::session::SessionSummary, HarnessError> {
        Err(HarnessError::Message(format!(
            "this frontend cannot resume session `{id}`"
        )))
    }

    /// Starts a new session, leaving the current one stored.
    ///
    /// The transcript, usage and compaction are cleared; the model, the reasoning
    /// level, the tools and the workspace stay. A session store, when the runtime
    /// has one, gains a fresh entry: the previous session keeps its own file and
    /// can be resumed later. It refuses while a run is active — a session is not
    /// reset under a turn that is still writing to it.
    async fn new_session(&self) -> Result<crate::session::SessionSummary, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot start a new session".to_string(),
        ))
    }

    /// Every slash command a frontend may run, in registration order.
    fn commands(&self) -> Vec<crate::commands::CommandDescriptor> {
        Vec::new()
    }

    /// Runs one slash command by name or alias.
    async fn run_command(
        &self,
        name: &str,
        _args: &str,
    ) -> Result<crate::commands::CommandOutcome, HarnessError> {
        Err(HarnessError::UnknownCommand(name.to_string()))
    }

    /// Searches the marketplace.
    async fn search_skills(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<crate::marketplace::MarketplaceSkill>, HarnessError> {
        Err(HarnessError::Marketplace(
            crate::marketplace::MarketplaceError::Unavailable(
                "no skills marketplace is configured".to_string(),
            ),
        ))
    }

    /// Resolves one skill on the marketplace.
    async fn skill_info(
        &self,
        _name: &str,
    ) -> Result<crate::marketplace::MarketplaceSkill, HarnessError> {
        Err(HarnessError::Marketplace(
            crate::marketplace::MarketplaceError::Unavailable(
                "no skills marketplace is configured".to_string(),
            ),
        ))
    }

    /// Installs a skill and re-scans the local packages so it is usable at once.
    async fn install_skill(
        &self,
        _name: &str,
        _scope: crate::marketplace::InstallScope,
    ) -> Result<crate::marketplace::InstallReport, HarnessError> {
        Err(HarnessError::Marketplace(
            crate::marketplace::MarketplaceError::Unavailable(
                "no skills marketplace is configured".to_string(),
            ),
        ))
    }

    /// Updates an installed skill.
    async fn update_skill(
        &self,
        _name: &str,
        _scope: crate::marketplace::InstallScope,
    ) -> Result<crate::marketplace::InstallReport, HarnessError> {
        Err(HarnessError::Marketplace(
            crate::marketplace::MarketplaceError::Unavailable(
                "no skills marketplace is configured".to_string(),
            ),
        ))
    }

    /// Removes an installed skill.
    async fn remove_skill(
        &self,
        _name: &str,
        _scope: crate::marketplace::InstallScope,
    ) -> Result<crate::marketplace::RemoveReport, HarnessError> {
        Err(HarnessError::Marketplace(
            crate::marketplace::MarketplaceError::Unavailable(
                "no skills marketplace is configured".to_string(),
            ),
        ))
    }
}

/// What a command may do to the runtime.
///
/// [`FrontendApi`] is a frontend's whole view: it can start runs, answer
/// interactions, change the model and install skills. A command needs a much
/// smaller slice, and handing it the whole interface let a `/help` reach every
/// capability — and forced every test double to implement all of it.
///
/// This trait is the slice. It is a supertrait of [`FrontendApi`], so a frontend
/// implements one `impl` per trait and the runtime hands commands
/// `&dyn CommandApi`.
#[async_trait]
pub trait CommandApi {
    /// Current state snapshot.
    ///
    /// Named differently from [`FrontendApi::snapshot`] so that a type
    /// implementing both has no ambiguous call site.
    fn command_snapshot(&self) -> AgentSnapshot;

    /// Writes the session now, when a store is configured.
    async fn save_session(&self) -> Result<Option<std::path::PathBuf>, HarnessError> {
        Ok(None)
    }

    /// Summarizes the older part of the transcript (`/compact`).
    async fn compact(
        &self,
        _focus: Option<String>,
    ) -> Result<crate::compaction::CompactionOutcome, HarnessError> {
        Err(HarnessError::Compaction(
            crate::compaction::CompactionError::Disabled,
        ))
    }

    /// The name of the session in force, when one was set.
    fn command_session_name(&self) -> Option<String> {
        None
    }

    /// Starts a fresh session in the same workspace (`/clear`).
    async fn new_session(&self) -> Result<crate::session::SessionSummary, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot start a new session".to_string(),
        ))
    }

    /// Names the current session, or clears the name with a blank string.
    async fn rename_session(
        &self,
        _name: &str,
    ) -> Result<crate::session::SessionSummary, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot rename a session".to_string(),
        ))
    }

    /// Re-initializes the extension set (`/reload`).
    async fn reload_extensions(&self) -> Result<ReloadReport, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot reload extensions".to_string(),
        ))
    }

    /// Every discovered skill with its activation state.
    fn skills(&self) -> Vec<crate::skills::SkillState> {
        Vec::new()
    }

    /// Problems found while indexing skills.
    fn skill_diagnostics(&self) -> Vec<String> {
        Vec::new()
    }

    /// Searches the marketplace.
    async fn search_skills(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<crate::marketplace::MarketplaceSkill>, HarnessError> {
        Err(marketplace_unavailable())
    }

    /// Resolves one skill on the marketplace.
    async fn skill_info(
        &self,
        _name: &str,
    ) -> Result<crate::marketplace::MarketplaceSkill, HarnessError> {
        Err(marketplace_unavailable())
    }

    /// Installs a skill and re-scans the local packages.
    async fn install_skill(
        &self,
        _name: &str,
        _scope: crate::marketplace::InstallScope,
    ) -> Result<crate::marketplace::InstallReport, HarnessError> {
        Err(marketplace_unavailable())
    }

    /// Updates an installed skill.
    async fn update_skill(
        &self,
        _name: &str,
        _scope: crate::marketplace::InstallScope,
    ) -> Result<crate::marketplace::InstallReport, HarnessError> {
        Err(marketplace_unavailable())
    }

    /// Removes an installed skill.
    async fn remove_skill(
        &self,
        _name: &str,
        _scope: crate::marketplace::InstallScope,
    ) -> Result<crate::marketplace::RemoveReport, HarnessError> {
        Err(marketplace_unavailable())
    }

    /// Login methods of `provider`, empty when it declares none.
    fn auth_methods(&self, _provider: &crate::ids::ProviderId) -> Vec<crate::auth::AuthMethod> {
        Vec::new()
    }

    /// Runs one login method and stores the credential it returns.
    ///
    /// The whole flow — prompts, browser, verification — belongs to the
    /// provider; this only routes the interaction, stores the result and
    /// re-resolves the catalog so the new credential is used immediately.
    async fn log_in(
        &self,
        _provider: &crate::ids::ProviderId,
        _method: &str,
    ) -> Result<crate::auth::LoginReport, HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot sign a provider in".to_string(),
        ))
    }

    /// Forgets the stored credential of `provider`.
    async fn log_out(&self, _provider: &crate::ids::ProviderId) -> Result<(), HarnessError> {
        Err(HarnessError::Message(
            "this frontend cannot sign a provider out".to_string(),
        ))
    }
}

fn marketplace_unavailable() -> HarnessError {
    HarnessError::Marketplace(crate::marketplace::MarketplaceError::Unavailable(
        "no skills marketplace is configured".to_string(),
    ))
}

/// Outcome of [`FrontendApi::reload_extensions`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReloadReport {
    /// Lifecycle state of every extension after the reload.
    pub extensions: Vec<ExtensionState>,
    /// The provider catalogs after the reload.
    pub models: Vec<ModelInfo>,
    /// Tools available after the reload, in composition order.
    pub tools: Vec<crate::tools::ToolDescriptor>,
    /// The model selected after the reload, `None` when no provider offers one.
    pub model: Option<ModelInfo>,
    /// How long the reload took.
    pub duration_ms: u64,
}

impl ReloadReport {
    /// Number of extensions that are active after the reload.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.extensions
            .iter()
            .filter(|state| state.stage.is_usable())
            .count()
    }

    /// Ids and reasons of extensions that failed.
    #[must_use]
    pub fn failures(&self) -> Vec<(&str, &str)> {
        self.extensions
            .iter()
            .filter(|state| state.stage == ExtensionStage::Failed)
            .map(|state| (state.id.as_str(), state.error.as_deref().unwrap_or("")))
            .collect()
    }
}

/// Extension failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ExtensionError {
    /// Two extensions declared the same id.
    #[error("duplicate extension id: {id}")]
    DuplicateId {
        /// The duplicated id.
        id: String,
    },
    /// A provider id is already registered.
    #[error("duplicate provider id: {id}")]
    DuplicateProvider {
        /// The duplicated provider id.
        id: String,
    },
    /// A frontend id is already registered.
    #[error("duplicate frontend id: {id}")]
    DuplicateFrontend {
        /// The duplicated frontend id.
        id: String,
    },
    /// A tool name is already registered.
    #[error("duplicate tool name: {name}")]
    DuplicateTool {
        /// The duplicated tool name.
        name: String,
    },
    /// A command name or alias is already registered.
    #[error("duplicate command name: {name}")]
    DuplicateCommand {
        /// The duplicated name or alias.
        name: String,
    },
    /// The manifest is unusable.
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    /// Configuration is missing or invalid.
    #[error("configuration error: {0}")]
    Config(String),
    /// `initialize()` failed.
    #[error("initialization failed: {0}")]
    Initialize(String),
    /// `shutdown()` failed.
    #[error("shutdown failed: {0}")]
    Shutdown(String),
    /// Registration failed.
    #[error("registration failed: {0}")]
    Registration(String),
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

impl ExtensionError {
    /// Convenience constructor for configuration failures.
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    /// Convenience constructor for initialization failures.
    pub fn initialize(message: impl Into<String>) -> Self {
        Self::Initialize(message.into())
    }
}

/// Frontend failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FrontendError {
    /// The interface could not start (terminal, rendering, etc.).
    #[error("startup failed: {0}")]
    Startup(String),
    /// The interface stopped because of an I/O error.
    #[error("i/o error: {0}")]
    Io(String),
    /// The harness rejected a command.
    #[error("harness error: {0}")]
    Harness(String),
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

impl From<HarnessError> for FrontendError {
    fn from(value: HarnessError) -> Self {
        Self::Harness(value.to_string())
    }
}
