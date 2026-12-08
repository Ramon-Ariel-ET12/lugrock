//! Harness configuration: the knobs a composition layer sets before the runtime
//! is built, their defaults, and the validation that keeps an unusable
//! combination from starting.
//!
//! [`HarnessConfig`] is data only — no I/O, no task. The builder
//! ([`crate::runtime::harness::HarnessBuilder`]) consumes it, creates the
//! directories, starts extensions and constructs the runtime. Persisted settings
//! (the `<config dir>/config.toml` file) are separate: they record what the user
//! chose (`/settings`), and the composition layer turns them into this struct.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::api::{AgentHooks, ExtensionConfig, QueueMode, ThinkingLevel, Tool, ToolExecutionMode};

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
    pub skill_roots: Vec<crate::api::SkillRoot>,
    /// Skill budgets and switches.
    pub skill_config: crate::skills::SkillConfig,
    /// Skills marketplace, when the composition layer provides one.
    pub marketplace: Option<crate::api::SharedMarketplace>,
    /// Scope a marketplace install uses, when the composition layer set one.
    pub skills_scope: Option<crate::api::InstallScope>,
    /// Directory `/context` writes its markdown to.
    pub export_dir: Option<std::path::PathBuf>,
    /// Extra commands the composition layer adds to the built-in set.
    pub commands: Vec<Arc<dyn crate::api::Command>>,
    /// Sections that are recomputed on every reload, in addition to the static
    /// [`Self::prompt_sections`]. This is how the composition layer keeps
    /// project instructions current without a restart.
    pub prompt_section_provider: Option<Arc<dyn crate::api::PromptSectionProvider>>,
    /// Per-extension configuration values.
    pub extension_configs: BTreeMap<String, ExtensionConfig>,
    /// Context compaction behaviour. Defaults to automatic compaction at 85% of
    /// the model's input limit.
    pub compaction: crate::api::CompactionConfig,
    /// Where provider credentials are kept, when the composition layer has a
    /// store. A provider that needs an account is unusable until `/login`
    /// succeeds, and the store is what survives a restart.
    pub credential_store: Option<Arc<dyn crate::api::CredentialStore>>,
    /// The user's configuration directory, when the composition layer has one.
    ///
    /// It is where the persisted settings live and what an extension package
    /// reads its own settings from. `None` keeps settings in memory.
    pub config_dir: Option<std::path::PathBuf>,
    /// Directory sessions are persisted in. `None` keeps a run in memory only.
    ///
    /// The layout is `<dir>/<session id>/{session.json,meta.json}`; see
    /// [`crate::sessions::store::SessionStore`].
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
            compaction: crate::api::CompactionConfig::default(),
            credential_store: None,
            config_dir: None,
            session_dir: None,
            event_capacity: 256,
            journal_capacity: 4096,
        }
    }
}

pub mod settings;

pub use self::settings::{SETTINGS_FILE, SettingsError, SettingsStore, resolve_frontend};
