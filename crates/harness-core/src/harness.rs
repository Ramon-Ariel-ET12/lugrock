//! Harness facade: builds the runtime, runs frontends, and exposes the public
//! command surface.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt as _;
use harness_api::{
    AccountCredits, AgentHooks, AgentSnapshot, CancellationReason, CatalogRefreshReport,
    CreditsCapability, ExecutionContext, ExtensionConfig, ExtensionError, ExtensionState, Frontend,
    FrontendApi, FrontendError, HarnessError, HarnessExtension, InteractionHost, InteractionId,
    InteractionOutcome, InteractionRequest, InteractionResponse, Message, ModelCatalog, ModelId,
    ModelInfo, PendingInteraction, QueueMode, RunId, SessionSummary, Subscription, ThinkingLevel,
    Tool, ToolExecutionMode,
};
use std::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::agent_loop::{Agent, RuntimeSettings};
use crate::event_bus::EventBus;
use crate::extension::{ExtensionHost, Registrar};
use crate::interaction::{InteractionHub, InteractionSupport};
use crate::policy::{PolicyGate, SessionWorkspace};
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
    /// The authorized workspace root. Defaults to the process working directory.
    ///
    /// It is canonicalized before it reaches an execution context, so policy
    /// decisions and tool working directories compare real paths.
    pub working_dir: Option<std::path::PathBuf>,
    /// Base directory for session workspaces. Defaults to the system temporary
    /// directory; a test passes a disposable directory.
    pub temp_root: Option<std::path::PathBuf>,
    /// Refuse every tool call when no tool policy is registered.
    ///
    /// The composition layer that ships a security policy sets this, so a policy
    /// extension that fails to load cannot silently leave the harness unguarded.
    pub require_tool_policy: bool,
    /// Pipeline hooks.
    pub hooks: AgentHooks,
    /// Named prompt sections supplied by the composition layer, such as project
    /// instructions read from `AGENTS.md`. They are merged into the leading
    /// system message; the core does no file I/O, so where they come from is the
    /// composition layer's decision.
    pub prompt_sections: BTreeMap<String, String>,
    /// Directories scanned for skill packages, in precedence order.
    pub skill_roots: Vec<harness_api::SkillRoot>,
    /// Skill budgets and switches.
    pub skill_config: crate::skills::SkillConfig,
    /// Skills marketplace, when the composition layer provides one.
    pub marketplace: Option<harness_api::SharedMarketplace>,
    /// Scope a marketplace install uses, when the composition layer set one.
    pub skills_scope: Option<harness_api::InstallScope>,
    /// Directory `/context` writes its markdown to.
    pub export_dir: Option<std::path::PathBuf>,
    /// Extra commands the composition layer adds to the built-in set.
    pub commands: Vec<Arc<dyn harness_api::Command>>,
    /// Sections that are recomputed on every reload, in addition to the static
    /// [`Self::prompt_sections`]. This is how the composition layer keeps
    /// project instructions current without a restart.
    pub prompt_section_provider: Option<Arc<dyn harness_api::PromptSectionProvider>>,
    /// Per-extension configuration values.
    pub extension_configs: BTreeMap<String, ExtensionConfig>,
    /// Context compaction behaviour. Defaults to automatic compaction at 85% of
    /// the model's input limit.
    pub compaction: harness_api::CompactionConfig,
    /// Where provider credentials are kept, when the composition layer has a
    /// store. A provider that needs an account is unusable until `/login`
    /// succeeds, and the store is what survives a restart.
    pub credential_store: Option<Arc<dyn harness_api::CredentialStore>>,
    /// Directory sessions are persisted in. `None` keeps a run in memory only.
    ///
    /// The layout is `<dir>/<session id>/{session.json,meta.json}`; see
    /// [`crate::session::SessionStore`].
    pub session_dir: Option<std::path::PathBuf>,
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
            working_dir: None,
            temp_root: None,
            require_tool_policy: false,
            hooks: AgentHooks::default(),
            prompt_sections: BTreeMap::new(),
            prompt_section_provider: None,
            skill_roots: Vec::new(),
            skill_config: crate::skills::SkillConfig::default(),
            marketplace: None,
            skills_scope: None,
            export_dir: None,
            commands: Vec::new(),
            extension_configs: BTreeMap::new(),
            compaction: harness_api::CompactionConfig::default(),
            credential_store: None,
            session_dir: None,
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
        for command in crate::commands::builtin_commands() {
            registrar.register_builtin_command(command);
        }
        for command in &self.config.commands {
            registrar.register_builtin_command(command.clone());
        }
        let cancel = CancellationToken::new();
        // The session id is resolved once, here, and every later reader uses it:
        // the execution context, the interaction hub, the store and the agent all
        // name the same session. Deriving it twice let a fresh run log and claim
        // an id while writing its transcript under another.
        let session_id = self.config.session_id.clone().unwrap_or_else(|| {
            format!(
                "session-{}-{}",
                std::process::id(),
                harness_api::now_millis()
            )
        });
        // The interaction hub exists before any extension starts: a hook or a
        // command can ask for input as soon as it runs, and a frontend registered
        // later still finds the request waiting.
        let interactions = Arc::new(InteractionHub::new(
            Some(session_id.clone()),
            bus.clone(),
            cancel.clone(),
        ));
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
            event_capacity: self.config.event_capacity,
            journal_capacity: self.config.journal_capacity,
        };
        // Extensions register tools during initialize, so start them before the
        // state is built: the leading system message then declares the full set
        // instead of announcing it as a delta on the first request.
        extensions.start().await;

        // The session workspace is the runtime's, not an extension's: it is
        // created once here, handed to every policy through the execution
        // context, and removed when this harness is dropped. A second harness
        // (another session) gets its own directory.
        let working_dir = canonical_dir(
            self.config
                .working_dir
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into())),
        );
        let temp_root = self
            .config
            .temp_root
            .clone()
            .unwrap_or_else(std::env::temp_dir);
        let workspace = SessionWorkspace::open(&temp_root, &session_id).map_err(|error| {
            HarnessError::Message(format!("could not open the session workspace: {error}"))
        })?;
        let context = ExecutionContext::new(session_id.clone(), &working_dir, workspace.path());
        tracing::info!(
            session = %session_id,
            workspace = %working_dir.display(),
            scratch = %workspace.path().display(),
            owner = workspace.owns_session(),
            "session workspace"
        );

        // Skills come after extensions (providers may contribute packages) and
        // before the state, so the leading prompt carries the skill menu and the
        // tool loadout already contains the `skill` tool.
        let skills = crate::skills::SkillRuntime::new(
            self.config.skill_roots.clone(),
            extensions.registrar().skill_providers(),
            self.config.skill_config.clone(),
            bus.clone(),
        );
        skills.discover().await;
        // The session-name tool is part of the runtime, not an extension: only the
        // runtime can record a name. Without a session store there is nothing to
        // name, and a tool that always fails is worse than no tool at all.
        let session_dir = self
            .config
            .session_dir
            .clone()
            .map(crate::session::SessionStore::new);
        let namer: Option<Arc<dyn crate::session_name::SessionNamer>> = session_dir
            .clone()
            .map(|store| Arc::new(StoreSessionNamer::new(store, session_id.clone())) as Arc<_>);
        let mut tools = harness_tools(&self.config.tools, &extensions.tools(), &skills);
        if let Some(namer) = namer.clone() {
            tools.push(Arc::new(crate::session_name::SessionNameTool::new(namer)));
        }

        let mut state = AgentState::new(
            self.config.system_prompt.clone(),
            tools.clone(),
            self.config.thinking_level,
        );
        for (name, text) in &self.config.prompt_sections {
            state.set_prompt_section(name.clone(), text.clone());
        }
        if let Some(provider) = &self.config.prompt_section_provider {
            for (name, text) in provider.sections() {
                state.set_prompt_section(name, text);
            }
        }
        if let Some(section) = skills.index_section() {
            state.set_prompt_section(SKILLS_SECTION, section);
        }
        state.set_prompt_section(WORKSPACE_SECTION, workspace_section(&context));
        state.set_prompt_section(SESSION_SECTION, crate::session_name::session_name_section());
        let policy = PolicyGate::new(
            extensions.registrar().policies(),
            context.clone(),
            self.config.require_tool_policy,
        );
        tracing::info!(
            policies = ?policy.status().iter().map(|(id, _)| id).collect::<Vec<_>>(),
            "tool-call policy gateway"
        );
        let mut hooks = self.config.hooks.clone();
        if self.config.skill_config.enforce_allowed_tools {
            let guard: Arc<dyn harness_api::BeforeToolCallHook> =
                Arc::new(crate::skills::SkillToolGuard::new(skills.clone()));
            hooks.before_tool_call = Some(match hooks.before_tool_call.take() {
                Some(existing) => Arc::new(crate::skills::ChainedBeforeToolCall::new(vec![
                    existing, guard,
                ])),
                None => guard,
            });
        }
        let agent = Agent::new(
            state,
            bus,
            registry.clone(),
            extensions.clone(),
            hooks,
            settings,
            Some(session_id.clone()),
            self.config.steering_mode,
            self.config.follow_up_mode,
            self.config.compaction.clone(),
        );
        agent.set_skill_runtime(skills.clone());
        if let Some(store) = session_dir.clone() {
            let root = store.root().to_path_buf();
            match store.load(&session_id) {
                Ok(Some(file)) => {
                    let restored = agent.restore_session(&file);
                    // A session is its settings too: re-entering it must come back
                    // with the model and the reasoning level it was left with.
                    if let Some(model_id) = file.model.clone() {
                        if let Some((_, model)) = registry.find_model(&model_id).await {
                            agent.set_model(model);
                        } else {
                            tracing::warn!(
                                session = %session_id,
                                model = %model_id,
                                "the session's model is no longer offered; keeping the default"
                            );
                        }
                    }
                    if let Some(thinking) = file.thinking {
                        agent.set_thinking_level(thinking);
                    }
                    tracing::info!(
                        session = %session_id,
                        messages = restored,
                        checkpoint = file.compaction.is_some(),
                        path = %root.join(&session_id).display(),
                        "session restored"
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    // A corrupt session is reported, never silently replaced.
                    tracing::warn!(%error, session = %session_id, "session file not restored");
                }
            }
            if let Some(meta) = store
                .load(&session_id)
                .ok()
                .flatten()
                .map(|file| file.meta())
            {
                match crate::session::claim(&store, &meta.id) {
                    Ok(true) => tracing::info!(session = %meta.id, "session claimed"),
                    Ok(false) => tracing::warn!(
                        session = %meta.id,
                        "session is held by another live process; this run reads it only"
                    ),
                    Err(error) => tracing::warn!(%error, "session claim failed"),
                }
            }
            agent.set_session_store(store);
        }
        agent.set_policy(policy);

        // A stored credential is adopted before the catalog is fetched: a
        // provider that was signed in on an earlier run must not answer its
        // first request anonymously.
        if let Some(credentials) = self.config.credential_store.clone() {
            adopt_stored_credentials(&registry, &credentials).await;
        }

        // Load every provider's catalog before the frontend sees it: a first
        // snapshot without models is indistinguishable from a provider that
        // offers none. Failures are per-provider and never block the build.
        registry.catalog().await;

        // A session that came back with its own model keeps it: the default is
        // only for a harness that has no model yet.
        if agent.snapshot().model.is_none() {
            match registry.default_model().await {
                Some(model) => {
                    tracing::info!(
                        provider = %model.id.provider,
                        model = %model.id.model,
                        cost_class = ?model.cost_class,
                        "default model selected"
                    );
                    agent.set_model(model);
                }
                None => {
                    tracing::warn!(
                        "no provider registered a model; the harness starts without a model"
                    );
                }
            }
        }

        let commands = extensions.commands();
        let inner = Arc::new(Inner {
            agent,
            registry,
            extensions,
            skills,
            interactions,
            context: RwLock::new(context),
            store: self
                .config
                .session_dir
                .clone()
                .map(crate::session::SessionStore::new),
            credentials: self.config.credential_store.clone(),
            workspace: Arc::new(workspace),
            require_tool_policy: self.config.require_tool_policy,
            commands,
            skills_scope: self.config.skills_scope.clone(),
            export_dir: self.config.export_dir.clone(),
            prompt_section_provider: self.config.prompt_section_provider.clone(),
            marketplace: self.config.marketplace.clone(),
            base_tools: self.config.tools,
            cancel,
        });
        // Hooks and tools ask through a weak router: they get the request
        // routing of the harness without keeping it alive.
        inner.agent.set_interactions(Arc::new(InteractionRouter {
            inner: Arc::downgrade(&inner),
        }));
        refresh_credits(&inner).await;
        Ok(Harness { inner })
    }
}

/// Name of the prompt section that lists the skills the model may activate.
pub const SKILLS_SECTION: &str = "skills";

/// Name of the prompt section that names the workspace and scratch directory.
pub const WORKSPACE_SECTION: &str = "workspace";

/// Name of the prompt section that tells the model to name the session.
pub const SESSION_SECTION: &str = "session";

/// The `session_name` tool's view of the session store.
///
/// The tool is built before the `Agent` exists (the tool set is part of the
/// state the agent is created with), so it works against the store and the id
/// directly rather than through the runtime that will own them.
struct StoreSessionNamer {
    store: crate::session::SessionStore,
    session_id: String,
}

impl StoreSessionNamer {
    fn new(store: crate::session::SessionStore, session_id: String) -> Self {
        Self { store, session_id }
    }
}

impl crate::session_name::SessionNamer for StoreSessionNamer {
    fn name(&self) -> Option<String> {
        let name = self.store.meta(&self.session_id).ok().flatten()?.name;
        let name = name.trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    fn rename(&self, name: &str) -> Result<String, String> {
        // A name set before the first turn has to create the slot: the save that
        // turn performs would otherwise start from a record without it.
        if self.store.meta(&self.session_id).ok().flatten().is_none() {
            let workspace = std::env::current_dir().unwrap_or_default();
            self.store.create(&self.session_id, workspace)?;
            crate::session::claim(&self.store, &self.session_id)?;
        }
        let meta = self.store.rename(&self.session_id, name)?;
        tracing::info!(session = %self.session_id, name = %meta.name, "session named");
        Ok(meta.name)
    }
}

/// What the model is told about where it may work.
fn workspace_section(context: &ExecutionContext) -> String {
    format!(
        "Working directory (the authorized workspace): {}\n\
         Session scratch directory (private, mode 0700, removed when the session ends): {}\n\
         Use the scratch directory for throwaway files. Writes outside the working \
         directory and the scratch directory, and access to sensitive files, may be \
         refused by the active security policy.",
        context.working_dir.display(),
        context.scratch_dir.display()
    )
}

/// Reads the execution context, recovering from a poisoned lock: a panicking
/// policy must not make the harness unusable.
fn read_context(inner: &Arc<Inner>) -> std::sync::RwLockReadGuard<'_, ExecutionContext> {
    inner
        .context
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Inner {
    /// The workspace the runtime operates in.
    fn workspace_dir(&self) -> std::path::PathBuf {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .working_dir
            .clone()
    }

    /// Points the runtime at another session without moving the workspace.
    fn set_session_id(&self, id: &str) {
        self.context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_id = id.to_string();
    }

    /// The session id in force.
    fn session_id(&self) -> String {
        self.context
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_id
            .clone()
    }

    /// Persisted sessions, newest activity first, with liveness resolved.
    fn sessions(&self) -> Vec<SessionSummary> {
        let Some(store) = &self.store else {
            return Vec::new();
        };
        match store.list() {
            Ok(metas) => metas
                .into_iter()
                .map(|meta| {
                    let in_use = crate::session::is_active(&meta);
                    SessionSummary::new(meta, in_use)
                })
                .collect(),
            Err(error) => {
                // A broken session directory is reported, never hidden: the
                // selector then says the list could not be read.
                tracing::warn!(%error, "session listing failed");
                Vec::new()
            }
        }
    }

    /// The name recorded for the session in force, when one was set.
    fn session_name(&self) -> Option<String> {
        let store = self.store.clone()?;
        let id = self.session_id();
        let name = store.meta(&id).ok().flatten()?.name;
        let name = name.trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    /// Names the session in force, or clears the name with a blank string.
    fn rename_session(&self, name: &str) -> Result<SessionSummary, HarnessError> {
        let store = self.store.clone().ok_or_else(|| {
            HarnessError::Message(
                "this harness keeps no sessions: start it with a session directory".to_string(),
            )
        })?;
        let id = self.session_id();
        // A session is named from the moment it is named, not from its first
        // answer: creating the slot here means a name set before the first turn
        // survives the save that turn performs.
        if store.meta(&id).ok().flatten().is_none() {
            store
                .create(&id, self.workspace_dir())
                .map_err(HarnessError::Message)?;
            if let Err(error) = crate::session::claim(&store, &id) {
                tracing::warn!(%error, session = %id, "the session could not be claimed");
            }
        }
        let meta = store.rename(&id, name).map_err(HarnessError::Message)?;
        tracing::info!(session = %id, name = %meta.name, "session named");
        let in_use = crate::session::is_active(&meta);
        Ok(SessionSummary::new(meta, in_use))
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // Only this process's claim is released; a session another process took
        // over keeps its marker.
        if let Some(store) = &self.store {
            let id = self.session_id();
            let _ = crate::session::release(store, &id);
        }
    }
}

/// Resumes a persisted session in the same process.
///
/// The current session is written first, so switching never loses a turn. The
/// execution context then moves to the session's own workspace, which is what
/// makes the tools and the policy operate there; a workspace that no longer
/// exists is refused instead of being replaced by the current one.
async fn resume_session(inner: &Arc<Inner>, id: &str) -> Result<SessionSummary, HarnessError> {
    if inner.agent.is_running() {
        return Err(HarnessError::AlreadyRunning);
    }
    let store = inner.store.clone().ok_or_else(|| {
        HarnessError::Message(
            "this harness keeps no sessions: start it with a session directory".to_string(),
        )
    })?;
    let meta = store
        .meta(id)
        .map_err(HarnessError::Message)?
        .ok_or_else(|| {
            HarnessError::Message(format!("no session `{id}` in {}", store.root().display()))
        })?;
    if crate::session::held_by_another(&meta, std::process::id()) {
        let pid = meta.active.map_or(0, |active| active.pid);
        return Err(HarnessError::Message(format!(
            "session `{id}` is in use by process {pid}; close it there first"
        )));
    }
    let workspace = std::fs::canonicalize(&meta.workspace).map_err(|error| {
        HarnessError::Message(format!(
            "the workspace of session `{id}` ({}) cannot be opened: {error}.              The session is left untouched rather than moved to another directory",
            meta.workspace.display()
        ))
    })?;
    if !workspace.is_dir() {
        return Err(HarnessError::Message(format!(
            "the workspace of session `{id}` ({}) is not a directory",
            workspace.display()
        )));
    }
    let file = store
        .load(id)
        .map_err(HarnessError::Message)?
        .ok_or_else(|| {
            HarnessError::Message(format!("the transcript of session `{id}` is missing"))
        })?;

    let previous = inner.session_id();
    // Write the session being left, but only when it holds a conversation: an
    // untouched harness must not leave an empty row behind just because the user
    // opened the selector.
    let has_history = inner
        .agent
        .snapshot()
        .messages
        .iter()
        .any(|message| !matches!(message, Message::System(_)));
    if has_history && let Err(error) = inner.agent.save_session() {
        tracing::warn!(%error, session = %previous, "the previous session could not be written");
    }
    let _ = crate::session::release(&store, &previous);

    inner.agent.set_session_id(Some(id.to_string()));
    let restored = inner.agent.restore_session(&file);
    inner.agent.set_session_store(store.clone());
    {
        let context = ExecutionContext::new(id, &workspace, inner.workspace.path());
        inner
            .agent
            .set_prompt_section(WORKSPACE_SECTION, workspace_section(&context));
        *inner
            .context
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context;
    }
    // Project instructions belong to the workspace, so the provider follows the
    // session. Sections it no longer returns are removed by the refresh.
    if let Some(provider) = &inner.prompt_section_provider {
        provider.set_root(&workspace);
    }
    refresh_prompt_sections(inner);
    refresh_policy(inner);
    // Restoring a setting *after* the workspace is installed in the policy: the
    // write a model change makes takes its workspace from there, and doing it
    // earlier would record the directory the process started in as the session's.
    if let Some(model) = file.model.clone()
        && set_model(inner, model).await.is_err()
    {
        tracing::warn!(session = %id, "the session's model is no longer offered; keeping the current one");
    }
    if let Some(thinking) = file.thinking {
        inner.agent.set_thinking_level(thinking);
    }
    let claimed = crate::session::claim(&store, id).map_err(HarnessError::Message)?;
    tracing::info!(
        session = %id,
        messages = restored,
        workspace = %workspace.display(),
        claimed,
        "session resumed"
    );

    let meta = store
        .meta(id)
        .map_err(HarnessError::Message)?
        .unwrap_or(meta);
    let in_use = crate::session::is_active(&meta);
    Ok(SessionSummary::new(meta, in_use))
}

/// Starts a new session: the current transcript is written and released, then a
/// fresh session is created in the same workspace and the conversation cleared.
///
/// Settings survive the switch — the model, the reasoning level, the mode and the
/// tools describe the environment, not the turn. Everything the transcript owned
/// goes: usage, the compaction checkpoint, the queues, the error.
fn new_session(inner: &Arc<Inner>) -> Result<SessionSummary, HarnessError> {
    if inner.agent.is_running() {
        return Err(HarnessError::AlreadyRunning);
    }
    let previous = inner.session_id();
    // Save before releasing: the session being left has to stay resumable, and an
    // untouched harness must not leave an empty row behind.
    let has_history = inner
        .agent
        .snapshot()
        .messages
        .iter()
        .any(|message| !matches!(message, Message::System(_)));
    if has_history && let Err(error) = inner.agent.save_session() {
        tracing::warn!(%error, session = %previous, "the previous session could not be written");
    }

    let workspace = inner.workspace_dir();
    let (id, meta) = if let Some(store) = inner.store.clone() {
        let _ = crate::session::release(&store, &previous);
        let id = crate::session::fresh_id(&store);
        let file = store
            .create(&id, workspace.clone())
            .map_err(HarnessError::Message)?;
        inner.agent.set_session_store(store.clone());
        // Claimed like a resumed session: this process is writing to it.
        if let Err(error) = crate::session::claim(&store, &id) {
            tracing::warn!(%error, session = %id, "the new session could not be claimed");
        }
        let meta = store
            .meta(&id)
            .map_err(HarnessError::Message)?
            .unwrap_or_else(|| file.meta());
        (id, meta)
    } else {
        // No store: the switch still means a new session id, so provider
        // requests and logs carry the boundary.
        let id = crate::session::fresh_id_without_store();
        let now = harness_api::now_millis();
        let meta = harness_api::SessionMeta {
            version: harness_api::SESSION_META_VERSION,
            id: id.clone(),
            name: String::new(),
            title: String::new(),
            workspace: workspace.clone(),
            created_at: now,
            updated_at: now,
            model: None,
            messages: 1,
            active: None,
        };
        (id, meta)
    };

    inner.agent.set_session_id(Some(id.clone()));
    inner.set_session_id(&id);
    inner.agent.reset_conversation();
    tracing::info!(session = %id, previous = %previous, workspace = %workspace.display(), "new session");
    let in_use = crate::session::is_active(&meta);
    Ok(SessionSummary::new(meta, in_use))
}

/// Resolves a directory to a real path, falling back to the path as given when
/// it cannot be canonicalized (a missing directory is a runtime error later).
fn canonical_dir(path: std::path::PathBuf) -> std::path::PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

struct Inner {
    agent: Arc<Agent>,
    registry: Arc<ProviderRegistry>,
    extensions: Arc<ExtensionHost>,
    skills: Arc<crate::skills::SkillRuntime>,
    interactions: Arc<InteractionHub>,
    /// The execution context every policy and tool call sees. It changes when a
    /// persisted session is resumed: that session's workspace is its own.
    context: RwLock<ExecutionContext>,
    /// Persisted sessions, when the composition layer configured a directory.
    store: Option<crate::session::SessionStore>,
    /// Provider credentials, when the composition layer configured a store.
    credentials: Option<Arc<dyn harness_api::CredentialStore>>,
    /// Keeps the session workspace alive for the harness's lifetime; its `Drop`
    /// removes the directory.
    workspace: Arc<SessionWorkspace>,
    /// True when a policy is mandatory (refuses calls when none is registered).
    require_tool_policy: bool,
    commands: Vec<Arc<dyn harness_api::Command>>,
    skills_scope: Option<harness_api::InstallScope>,
    export_dir: Option<std::path::PathBuf>,
    prompt_section_provider: Option<Arc<dyn harness_api::PromptSectionProvider>>,
    marketplace: Option<harness_api::SharedMarketplace>,
    /// Tools supplied by the composition layer, kept across reloads.
    base_tools: Vec<Arc<dyn Tool>>,
    cancel: CancellationToken,
}

/// Composition tools, then extension tools, then the `skill` tool when skills
/// exist; deduplicated by name with the more specific layer winning.
fn harness_tools(
    base: &[Arc<dyn Tool>],
    extensions: &[Arc<dyn Tool>],
    skills: &Arc<crate::skills::SkillRuntime>,
) -> Vec<Arc<dyn Tool>> {
    let mut tools = merged_tools(base, extensions);
    if !skills.is_empty()
        && !tools
            .iter()
            .any(|tool| tool.descriptor().name == crate::skills::SKILL_TOOL_NAME)
    {
        tools.push(Arc::new(crate::skills::SkillTool::new(skills.clone())));
    }
    tools
}

/// Re-applies the composition layer's sections (project instructions, for
/// example) so editing them and running `/reload` is enough to pick the change
/// up. Sections the provider no longer returns are removed, not left stale.
fn refresh_prompt_sections(inner: &Arc<Inner>) {
    let Some(provider) = &inner.prompt_section_provider else {
        return;
    };
    let sections = provider.sections();
    let current = inner
        .agent
        .snapshot()
        .messages
        .iter()
        .find_map(|message| match message {
            harness_api::Message::System(system) => Some(system.sections.clone()),
            _ => None,
        })
        .unwrap_or_default();
    for (name, text) in &sections {
        if current.get(name) != Some(text) {
            inner.agent.set_prompt_section(name.clone(), text.clone());
        }
    }
    for name in current.keys() {
        if !sections.contains_key(name)
            && !matches!(name.as_str(), crate::state::TOOLS_SECTION | SKILLS_SECTION)
        {
            inner.agent.remove_prompt_section(name);
        }
    }
    tracing::info!(sections = ?sections.keys().collect::<Vec<_>>(), "prompt sections refreshed");
}

/// Rebuilds the gateway from the policies the reloaded extensions registered.
///
/// The execution context is unchanged: a reload must not silently move the
/// session into a different workspace.
fn refresh_policy(inner: &Arc<Inner>) {
    let policies = inner.extensions.registrar().policies();
    let names = policies
        .iter()
        .map(|policy| policy.id())
        .collect::<Vec<_>>()
        .join(", ");
    inner.agent.set_policy(PolicyGate::new(
        policies,
        read_context(inner).clone(),
        inner.require_tool_policy,
    ));
    tracing::info!(policies = %names, "tool-call policy gateway after reload");
}

/// Re-syncs the skill menu with the index after discovery.
fn refresh_skill_section(agent: &Arc<Agent>, skills: &Arc<crate::skills::SkillRuntime>) {
    match skills.index_section() {
        Some(section) => agent.set_prompt_section(SKILLS_SECTION, section),
        None => agent.remove_prompt_section(SKILLS_SECTION),
    }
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

    /// The execution context every policy evaluates in.
    #[must_use]
    pub fn execution_context(&self) -> ExecutionContext {
        read_context(&self.inner).clone()
    }

    /// The session's private scratch directory.
    #[must_use]
    pub fn workspace_path(&self) -> &std::path::Path {
        self.inner.workspace.path()
    }

    /// One `(id, summary)` row per active tool policy.
    #[must_use]
    pub fn policy_status(&self) -> Vec<(String, String)> {
        self.inner
            .agent
            .policy()
            .map_or_else(Vec::new, |gate| gate.status())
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

    /// The provider-agnostic model catalog snapshot (no network request).
    #[must_use]
    pub fn model_catalog(&self) -> ModelCatalog {
        self.inner.registry.snapshot()
    }

    /// Fetches the live catalog again, for one provider or all of them.
    ///
    /// A failed refresh keeps the previously published models and reports the
    /// failure per provider.
    pub async fn refresh_model_catalog(
        &self,
        provider: Option<String>,
    ) -> Result<CatalogRefreshReport, HarnessError> {
        self.inner.registry.refresh(provider.as_deref()).await
    }

    /// Selects a model by id.
    pub async fn set_model(&self, id: ModelId) -> Result<ModelInfo, HarnessError> {
        set_model(&self.inner, id).await
    }

    /// Every mode the attached extensions offer.
    #[must_use]
    pub fn modes(&self) -> Vec<harness_api::ModeInfo> {
        self.inner.extensions.registrar().mode_list()
    }

    /// The mode currently in effect, when an extension offers modes.
    #[must_use]
    pub fn active_mode(&self) -> Option<harness_api::ModeInfo> {
        self.inner.extensions.registrar().active_mode()
    }

    /// Switches the active mode by id.
    ///
    /// # Errors
    ///
    /// Fails when no extension offers modes, or the id is unknown.
    pub fn set_mode(&self, id: &str) -> Result<harness_api::ModeInfo, HarnessError> {
        self.inner.extensions.registrar().set_mode(id)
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
        // Every interface is gone, so nothing can answer a request that is still
        // waiting: retire them explicitly instead of leaving a requester hanging.
        let retired = self
            .inner
            .interactions
            .cancel_all(CancellationReason::Closed, None)
            .await;
        if retired > 0 {
            tracing::warn!(
                requests = retired,
                "frontends exited with interaction requests pending"
            );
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
    ///
    /// Pending interaction requests are retired first: an interface that is
    /// closing must not leave a hook or a tool waiting for an answer that can
    /// never come.
    pub async fn shutdown(&self) {
        let retired = self
            .inner
            .interactions
            .cancel_all(CancellationReason::ShuttingDown, None)
            .await;
        if retired > 0 {
            tracing::debug!(requests = retired, "interactions retired by shutdown");
        }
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
    let tools = harness_tools(&inner.base_tools, &inner.extensions.tools(), &inner.skills);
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
    // A dialog that belongs to the outgoing set of extensions would never be
    // answered after the reload: retire it before the interfaces are reset.
    inner
        .interactions
        .cancel_all(CancellationReason::Superseded, None)
        .await;
    let started = std::time::Instant::now();
    let previous = inner.agent.snapshot().model;

    inner.extensions.reload().await;
    // A reloaded extension is a fresh provider (a hosted one is a new process),
    // so the stored credential has to reach it again before anything asks for a
    // catalog. Without this a signed-in provider comes back anonymous after
    // `/reload` and reports an auth error.
    if let Some(credentials) = inner.credentials.clone() {
        adopt_stored_credentials(&inner.registry, &credentials).await;
    }
    refresh_prompt_sections(inner);
    refresh_policy(inner);
    inner
        .skills
        .rebuild(inner.extensions.registrar().skill_providers())
        .await;
    refresh_skill_section(&inner.agent, &inner.skills);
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

/// Gives every registered provider the credential the store holds for it.
///
/// Run before the first catalog fetch and again after a login, so a provider
/// never answers anonymously out of an ordering accident.
async fn adopt_stored_credentials(
    registry: &Arc<ProviderRegistry>,
    store: &Arc<dyn harness_api::CredentialStore>,
) {
    for metadata in registry.metadata() {
        let Some(credential) = store.read(&metadata.id).await else {
            continue;
        };
        let Some(provider) = registry.provider(metadata.id.as_str()) else {
            continue;
        };
        tracing::debug!(provider = %metadata.id, "adopting the stored credential");
        provider.set_credential(credential);
    }
}

/// `/login`: runs one of a provider's methods and stores the result.
///
/// The flow belongs to the provider — it asks the questions, opens whatever it
/// opens, and verifies what it got. The runtime only routes the interaction to
/// an attached frontend, stores the credential and re-resolves the catalog, so
/// the provider is usable in the same run it was signed in.
async fn log_in(
    inner: &Arc<Inner>,
    provider_id: &harness_api::ProviderId,
    method_id: &str,
) -> Result<harness_api::LoginReport, HarnessError> {
    let Some(provider) = inner.registry.provider(provider_id.as_str()) else {
        return Err(HarnessError::NoProvider(provider_id.to_string()));
    };
    let store = inner.credentials.clone().ok_or_else(|| {
        HarnessError::Message(
            "no credential store is configured, so a login could not be saved".to_string(),
        )
    })?;
    let methods = provider.auth_methods();
    if methods.is_empty() {
        return Err(HarnessError::Message(format!(
            "{provider_id} declares no login method; it takes its credential from the environment"
        )));
    }
    let method = methods
        .into_iter()
        .find(|method| method.id == method_id)
        .ok_or_else(|| {
            HarnessError::Message(format!("{provider_id} has no login method `{method_id}`"))
        })?;
    if inner.agent.is_running() {
        return Err(HarnessError::AlreadyRunning);
    }
    // A login runs while the interface idles, but its own dialogs must be
    // retired if the process shuts down mid-flow.
    let cancel = inner.cancel.clone();
    let support = inner.interaction_support();
    let interaction = AuthRouter {
        inner: Arc::downgrade(inner),
        support,
        cancel: cancel.clone(),
    };
    let credential = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err(HarnessError::Message("the login was cancelled".to_string()));
        }
        result = (method.login)(Arc::new(interaction)) => result?,
    };
    if credential.provider != *provider_id {
        return Err(HarnessError::Message(format!(
            "the `{method_id}` flow returned a credential for `{}`, not `{provider_id}`",
            credential.provider
        )));
    }
    if let Err(reason) = provider.verify_credential(&credential).await {
        return Err(HarnessError::Message(reason));
    }
    store
        .write(credential.clone())
        .await
        .map_err(HarnessError::Message)?;
    provider.set_credential(credential.clone());

    // The credential usually unlocks the catalog. A refresh failure is not a
    // login failure: the status panel shows it, and the next refresh retries.
    if let Err(error) = inner.registry.refresh(Some(provider_id.as_str())).await {
        tracing::warn!(provider = %provider_id, %error, "catalog refresh after login failed");
    }
    if inner.agent.snapshot().model.is_none()
        && let Some(model) = inner.registry.default_model().await
    {
        inner.agent.set_model(model);
    }
    refresh_credits(inner).await;

    let summary = match credential.label.as_deref() {
        Some(label) => format!(
            "signed in to {} ({label})",
            provider.metadata().display_name
        ),
        None => format!("signed in to {}", provider.metadata().display_name),
    };
    tracing::info!(
        provider = %provider_id,
        method = %method_id,
        "provider signed in"
    );
    Ok(harness_api::LoginReport {
        provider: provider_id.clone(),
        method: method_id.to_string(),
        summary,
    })
}

/// `/logout`: forgets a provider's stored credential.
async fn log_out(
    inner: &Arc<Inner>,
    provider_id: &harness_api::ProviderId,
) -> Result<(), HarnessError> {
    let Some(store) = inner.credentials.clone() else {
        return Err(HarnessError::Message(
            "no credential store is configured".to_string(),
        ));
    };
    if inner.registry.provider(provider_id.as_str()).is_none() {
        return Err(HarnessError::NoProvider(provider_id.to_string()));
    }
    store
        .delete(provider_id)
        .await
        .map_err(HarnessError::Message)?;
    tracing::info!(provider = %provider_id, "provider signed out");
    Ok(())
}

/// The interaction surface an auth flow receives.
///
/// It asks through the same hub a tool uses, so one frontend, one queue and one
/// cancellation path cover pickers, prompts and login dialogs alike.
struct AuthRouter {
    inner: std::sync::Weak<Inner>,
    support: InteractionSupport,
    cancel: CancellationToken,
}

impl std::fmt::Debug for AuthRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthRouter")
            .field("attached", &self.inner.strong_count())
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl harness_api::AuthInteraction for AuthRouter {
    async fn ask(&self, request: InteractionRequest) -> Result<InteractionOutcome, HarnessError> {
        let Some(inner) = self.inner.upgrade() else {
            return Err(HarnessError::Interaction(
                harness_api::InteractionError::NoFrontend {
                    kind: request.kind(),
                },
            ));
        };
        inner
            .interactions
            .request(request, &self.support, &self.cancel)
            .await
    }

    fn progress(&self, message: &str) {
        // A login step is progress, not transcript: it is logged, and the
        // interface shows its own dialog. Publishing it as a message would put
        // "open this URL" in the conversation the model then reads.
        tracing::info!(target: "harness::auth", "{message}");
    }
}

async fn set_model(inner: &Arc<Inner>, id: ModelId) -> Result<ModelInfo, HarnessError> {
    let Some((_, model)) = inner.registry.find_model(&id).await else {
        return Err(HarnessError::UnknownModel(id));
    };
    inner.agent.set_model(model.clone());
    refresh_credits(inner).await;
    // Persist the choice right away: a session entered later must come back with
    // the model it was last given, not the one it started with.
    persist_settings(inner);
    Ok(model)
}

/// Writes the session's settings (model, reasoning level) when a session exists.
///
/// Best effort: a failure is logged, never surfaced — a model change must not
/// fail because the session directory is read-only.
fn persist_settings(inner: &Arc<Inner>) {
    if let Err(error) = inner.agent.save_session() {
        tracing::warn!(%error, "the session settings could not be written");
    }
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

impl Inner {
    /// What the attached frontends declared they can present.
    ///
    /// Read on every request: registering or reloading a frontend changes the
    /// answer without the hub having to be told.
    fn interaction_support(&self) -> InteractionSupport {
        let mut frontends = Vec::new();
        let mut kinds = std::collections::BTreeSet::new();
        for frontend in self.extensions.registrar().frontends() {
            let manifest = frontend.manifest();
            frontends.push(manifest.id);
            kinds.extend(manifest.interactions);
        }
        InteractionSupport::new(frontends, kinds)
    }

    async fn request_interaction(
        &self,
        request: InteractionRequest,
        cancel: CancellationToken,
    ) -> Result<InteractionOutcome, HarnessError> {
        let support = self.interaction_support();
        self.interactions.request(request, &support, &cancel).await
    }

    async fn respond_interaction(&self, response: InteractionResponse) -> Result<(), HarnessError> {
        self.interactions.respond(response).await
    }

    async fn cancel_interaction(
        &self,
        id: &InteractionId,
        reason: CancellationReason,
        detail: Option<String>,
    ) -> Result<(), HarnessError> {
        self.interactions.cancel(id, reason, detail).await
    }
}

/// The interaction surface a hook or a tool receives.
///
/// It holds the harness weakly: a request waiting in a tool must not keep the
/// runtime alive after the frontend is gone.
struct InteractionRouter {
    inner: std::sync::Weak<Inner>,
}

impl std::fmt::Debug for InteractionRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InteractionRouter")
            .field("attached", &self.inner.strong_count())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl InteractionHost for InteractionRouter {
    async fn request_interaction(
        &self,
        request: InteractionRequest,
        cancel: CancellationToken,
    ) -> Result<InteractionOutcome, HarnessError> {
        let Some(inner) = self.inner.upgrade() else {
            return Err(HarnessError::Interaction(
                harness_api::InteractionError::NoFrontend {
                    kind: request.kind(),
                },
            ));
        };
        inner.request_interaction(request, cancel).await
    }

    async fn respond_interaction(&self, response: InteractionResponse) -> Result<(), HarnessError> {
        let Some(inner) = self.inner.upgrade() else {
            return Err(HarnessError::Interaction(
                harness_api::InteractionError::Unknown { id: response.id },
            ));
        };
        inner.respond_interaction(response).await
    }

    async fn cancel_interaction(
        &self,
        id: &InteractionId,
        reason: CancellationReason,
        detail: Option<String>,
    ) -> Result<(), HarnessError> {
        let Some(inner) = self.inner.upgrade() else {
            return Err(HarnessError::Interaction(
                harness_api::InteractionError::Unknown { id: id.clone() },
            ));
        };
        inner.cancel_interaction(id, reason, detail).await
    }

    fn pending_interactions(&self) -> Vec<PendingInteraction> {
        self.inner
            .upgrade()
            .map_or_else(Vec::new, |inner| inner.interactions.pending())
    }
}

/// The interaction half of the frontend surface.
///
/// Both sides live on the same handle: a frontend answers requests through
/// `respond_interaction`, and a component that holds an `Arc<dyn InteractionHost>`
/// only sees `request_interaction` in practice. The routing decision — whether any
/// attached frontend can present the kind — is made here, so the hub itself never
/// has to know what a frontend is.
#[async_trait]
impl InteractionHost for AgentHandle {
    async fn request_interaction(
        &self,
        request: InteractionRequest,
        cancel: CancellationToken,
    ) -> Result<InteractionOutcome, HarnessError> {
        self.inner.request_interaction(request, cancel).await
    }

    async fn respond_interaction(&self, response: InteractionResponse) -> Result<(), HarnessError> {
        self.inner.respond_interaction(response).await
    }

    async fn cancel_interaction(
        &self,
        id: &InteractionId,
        reason: CancellationReason,
        detail: Option<String>,
    ) -> Result<(), HarnessError> {
        self.inner.cancel_interaction(id, reason, detail).await
    }

    fn pending_interactions(&self) -> Vec<PendingInteraction> {
        self.inner.interactions.pending()
    }
}

impl std::fmt::Debug for AgentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHandle")
            .field("snapshot", &self.inner.agent.snapshot())
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl harness_api::CommandApi for AgentHandle {
    fn command_snapshot(&self) -> AgentSnapshot {
        self.inner.agent.snapshot()
    }

    async fn save_session(&self) -> Result<Option<std::path::PathBuf>, HarnessError> {
        FrontendApi::save_session(self).await
    }

    async fn compact(
        &self,
        focus: Option<String>,
    ) -> Result<harness_api::CompactionOutcome, HarnessError> {
        FrontendApi::compact(self, focus).await
    }

    fn command_session_name(&self) -> Option<String> {
        self.inner.session_name()
    }

    async fn new_session(&self) -> Result<harness_api::SessionSummary, HarnessError> {
        FrontendApi::new_session(self).await
    }

    async fn rename_session(
        &self,
        name: &str,
    ) -> Result<harness_api::SessionSummary, HarnessError> {
        FrontendApi::rename_session(self, name).await
    }

    async fn reload_extensions(&self) -> Result<harness_api::ReloadReport, HarnessError> {
        FrontendApi::reload_extensions(self).await
    }

    fn skills(&self) -> Vec<harness_api::SkillState> {
        FrontendApi::skills(self)
    }

    fn skill_diagnostics(&self) -> Vec<String> {
        FrontendApi::skill_diagnostics(self)
    }

    async fn search_skills(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<harness_api::MarketplaceSkill>, HarnessError> {
        FrontendApi::search_skills(self, query, limit).await
    }

    async fn skill_info(&self, name: &str) -> Result<harness_api::MarketplaceSkill, HarnessError> {
        FrontendApi::skill_info(self, name).await
    }

    async fn install_skill(
        &self,
        name: &str,
        scope: harness_api::InstallScope,
    ) -> Result<harness_api::InstallReport, HarnessError> {
        FrontendApi::install_skill(self, name, scope).await
    }

    async fn update_skill(
        &self,
        name: &str,
        scope: harness_api::InstallScope,
    ) -> Result<harness_api::InstallReport, HarnessError> {
        FrontendApi::update_skill(self, name, scope).await
    }

    async fn remove_skill(
        &self,
        name: &str,
        scope: harness_api::InstallScope,
    ) -> Result<harness_api::RemoveReport, HarnessError> {
        FrontendApi::remove_skill(self, name, scope).await
    }

    fn auth_methods(&self, provider: &harness_api::ProviderId) -> Vec<harness_api::AuthMethod> {
        self.inner
            .registry
            .provider(provider.as_str())
            .map(|provider| provider.auth_methods())
            .unwrap_or_default()
    }

    async fn log_in(
        &self,
        provider: &harness_api::ProviderId,
        method: &str,
    ) -> Result<harness_api::LoginReport, HarnessError> {
        log_in(&self.inner, provider, method).await
    }

    async fn log_out(&self, provider: &harness_api::ProviderId) -> Result<(), HarnessError> {
        log_out(&self.inner, provider).await
    }
}

#[async_trait::async_trait]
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

    fn modes(&self) -> Vec<harness_api::ModeInfo> {
        self.inner.extensions.registrar().mode_list()
    }

    fn active_mode(&self) -> Option<harness_api::ModeInfo> {
        self.inner.extensions.registrar().active_mode()
    }

    async fn set_mode(&self, id: &str) -> Result<harness_api::ModeInfo, HarnessError> {
        self.inner.extensions.registrar().set_mode(id)
    }

    async fn models(&self) -> Vec<ModelInfo> {
        self.inner.registry.models().await
    }

    fn model_catalog(&self) -> ModelCatalog {
        self.inner.registry.snapshot()
    }

    async fn refresh_model_catalog(
        &self,
        provider: Option<String>,
    ) -> Result<CatalogRefreshReport, HarnessError> {
        self.inner.registry.refresh(provider.as_deref()).await
    }

    fn providers(&self) -> Vec<harness_api::ProviderMetadata> {
        self.inner.registry.metadata()
    }

    async fn reload_extensions(&self) -> Result<harness_api::ReloadReport, HarnessError> {
        reload_extensions(&self.inner).await
    }

    fn set_thinking_level(&self, level: ThinkingLevel) {
        self.inner.agent.set_thinking_level(level);
        // The level is part of the session: re-entering it must show the same
        // model and the same effort, even if no prompt was sent afterwards.
        persist_settings(&self.inner);
    }

    async fn credits(&self) -> Option<AccountCredits> {
        refresh_credits(&self.inner).await;
        self.inner.agent.snapshot().credits
    }

    fn extension_states(&self) -> Vec<ExtensionState> {
        self.inner.extensions.states()
    }

    fn context_budget(&self) -> Option<harness_api::ContextBudget> {
        self.inner.agent.context_budget()
    }

    fn compaction(&self) -> Option<harness_api::CompactionState> {
        self.inner.agent.compaction_state()
    }

    async fn compact(
        &self,
        focus: Option<String>,
    ) -> Result<harness_api::CompactionOutcome, HarnessError> {
        self.inner
            .agent
            .compact(
                harness_api::CompactionReason::Manual,
                focus,
                &self.inner.cancel,
            )
            .await
    }

    async fn save_session(&self) -> Result<Option<std::path::PathBuf>, HarnessError> {
        self.inner
            .agent
            .save_session()
            .map_err(HarnessError::Message)
    }

    fn sessions(&self) -> Vec<SessionSummary> {
        self.inner.sessions()
    }

    fn session_id(&self) -> Option<String> {
        Some(self.inner.session_id())
    }

    fn session_name(&self) -> Option<String> {
        self.inner.session_name()
    }

    async fn rename_session(&self, name: &str) -> Result<SessionSummary, HarnessError> {
        self.inner.rename_session(name)
    }

    async fn new_session(&self) -> Result<SessionSummary, HarnessError> {
        // The trait is async for a frontend's convenience; the switch itself is
        // file work, so this does not await anything.
        new_session(&self.inner)
    }

    async fn resume_session(&self, id: &str) -> Result<SessionSummary, HarnessError> {
        resume_session(&self.inner, id).await
    }

    fn commands(&self) -> Vec<harness_api::CommandDescriptor> {
        self.inner
            .commands
            .iter()
            .map(|command| command.descriptor())
            .collect()
    }

    async fn run_command(
        &self,
        name: &str,
        args: &str,
    ) -> Result<harness_api::CommandOutcome, HarnessError> {
        let name = name.trim().trim_start_matches('/');
        let command = self
            .inner
            .commands
            .iter()
            .find(|command| command.descriptor().answers_to(name))
            .cloned()
            .ok_or_else(|| HarnessError::UnknownCommand(name.to_string()))?;
        let frontend: Arc<dyn harness_api::FrontendApi + Send + Sync> = Arc::new(self.clone());
        let context = harness_api::CommandContext {
            api: frontend.clone(),
            frontend: Some(frontend),
            args: harness_api::CommandArgs::parse(args),
            cancel: self.inner.cancel.clone(),
            install_scope: self.inner.skills_scope.clone(),
            export_dir: self.inner.export_dir.clone(),
        };
        // A command is user-visible code like a tool: a panic must become an
        // error line, not a dead interface.
        let outcome = std::panic::AssertUnwindSafe(command.execute(context))
            .catch_unwind()
            .await;
        Ok(match outcome {
            Ok(outcome) => outcome,
            Err(_) => harness_api::CommandOutcome::error(format!(
                "command `/{name}` panicked; the harness kept running"
            )),
        })
    }

    fn skills(&self) -> Vec<harness_api::SkillState> {
        self.inner.skills.list()
    }

    fn skill_diagnostics(&self) -> Vec<String> {
        self.inner.skills.diagnostics()
    }

    async fn activate_skill(
        &self,
        name: &str,
        arguments: &str,
    ) -> Result<harness_api::SkillActivation, HarnessError> {
        let activation = self
            .inner
            .skills
            .activate(name, arguments, crate::skills::SkillCaller::User)
            .await?;
        refresh_skill_section(&self.inner.agent, &self.inner.skills);
        Ok(activation)
    }

    async fn deactivate_skill(&self, name: &str) -> Result<harness_api::SkillState, HarnessError> {
        let state = self.inner.skills.deactivate(name).await?;
        refresh_skill_section(&self.inner.agent, &self.inner.skills);
        Ok(state)
    }

    fn read_skill_resource(
        &self,
        name: &str,
        path: &str,
    ) -> Result<harness_api::SkillResource, HarnessError> {
        Ok(self.inner.skills.read_resource(name, path)?)
    }

    async fn rescan_skills(&self) -> Result<Vec<harness_api::SkillState>, HarnessError> {
        let skills = self.inner.skills.discover().await;
        refresh_skill_section(&self.inner.agent, &self.inner.skills);
        refresh_tools(&self.inner);
        Ok(skills)
    }

    fn marketplace(&self) -> Option<harness_api::SharedMarketplace> {
        self.inner.marketplace.clone()
    }

    async fn search_skills(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<harness_api::MarketplaceSkill>, HarnessError> {
        let marketplace = self.marketplace().ok_or_else(no_marketplace)?;
        let mut results = marketplace.search(query, limit).await?;
        let installed = self.installed_skill_names();
        for result in &mut results {
            result.installed = installed.contains(&result.name);
        }
        Ok(results)
    }

    async fn skill_info(&self, name: &str) -> Result<harness_api::MarketplaceSkill, HarnessError> {
        let marketplace = self.marketplace().ok_or_else(no_marketplace)?;
        let mut skill = marketplace.info(name).await?;
        skill.installed = self.installed_skill_names().contains(&skill.name);
        Ok(skill)
    }

    async fn install_skill(
        &self,
        name: &str,
        scope: harness_api::InstallScope,
    ) -> Result<harness_api::InstallReport, HarnessError> {
        let marketplace = self.marketplace().ok_or_else(no_marketplace)?;
        let report = marketplace.install(name, &scope).await?;
        self.rescan_skills().await?;
        Ok(report)
    }

    async fn update_skill(
        &self,
        name: &str,
        scope: harness_api::InstallScope,
    ) -> Result<harness_api::InstallReport, HarnessError> {
        let marketplace = self.marketplace().ok_or_else(no_marketplace)?;
        let report = marketplace.update(name, &scope).await?;
        self.rescan_skills().await?;
        Ok(report)
    }

    async fn remove_skill(
        &self,
        name: &str,
        scope: harness_api::InstallScope,
    ) -> Result<harness_api::RemoveReport, HarnessError> {
        let marketplace = self.marketplace().ok_or_else(no_marketplace)?;
        let report = marketplace.remove(name, &scope).await?;
        // Skills that vanish lose their activation; a rescan makes that visible
        // instead of leaving a stale entry in the menu.
        self.rescan_skills().await?;
        Ok(report)
    }
}

fn no_marketplace() -> HarnessError {
    HarnessError::Marketplace(harness_api::MarketplaceError::Unavailable(
        "no skills marketplace is configured; the composition layer provides one".to_string(),
    ))
}

impl AgentHandle {
    fn installed_skill_names(&self) -> std::collections::BTreeSet<String> {
        self.inner
            .skills
            .list()
            .iter()
            .map(|skill| skill.name.as_str().to_string())
            .collect()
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
