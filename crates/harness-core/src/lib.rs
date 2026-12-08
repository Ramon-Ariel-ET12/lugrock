//! The harness engine.
//!
//! One crate owns the whole engine: the agent loop and its state, the provider
//! infrastructure (transport, protocol adapters, catalog, auth, lifecycle),
//! tools and their execution gateway, sessions, commands, configuration, the
//! event bus, and the extension host — both linked-in and out-of-process.
//!
//! The contract extensions build against is [`api`], re-exported by the
//! `harness-sdk` crate. The engine owns it because the runtime, the provider
//! transport and the adapters all speak it; the SDK is the curated public face,
//! not a second copy.
//!
//! Nothing here names an extension or a user interface. A provider, a tool, a
//! policy and a frontend all arrive through [`api::HarnessExtension`], and a
//! harness with no extension at all is a supported configuration.

#![forbid(unsafe_code)]

pub mod api;
pub mod commands;
pub mod config;
pub mod events;
pub mod extensions;
pub mod hooks;
pub mod policies;
pub mod providers;
pub mod runtime;
pub mod sessions;
pub mod skills;
pub mod storage;
pub mod tools;

pub use self::api::{ActiveSession, SessionMeta};
pub use self::commands::builtin_commands;
pub use self::config::{DEFAULT_SYSTEM_PROMPT, HarnessConfig};
pub use self::events::EventBus;
pub use self::extensions::host::{ExtensionHost, Registrar};
pub use self::extensions::lifecycle::provider_host::ProviderHost;
pub use self::extensions::{
    Discovery, ExtensionRuntime, PackageState, Roots, Severity, TrustStore,
};
pub use self::policies::gate::{GateOutcome, PolicyGate};
pub use self::providers::catalog::ProviderCache;
pub use self::providers::protocols;
pub use self::providers::registry::ProviderRegistry;
pub use self::providers::transport;
pub use self::runtime::context_dump::request_markdown;
pub use self::runtime::interaction::{InteractionHub, InteractionSupport};
pub use self::runtime::queue::PendingQueue;
pub use self::runtime::{Agent, AgentHandle, Harness, HarnessBuilder, RuntimeSettings};
pub use self::sessions::name::{SESSION_NAME_TOOL_NAME, SessionNameTool, SessionNamer};
pub use self::sessions::store::{
    SessionFile, SessionStore, claim as claim_session, held_by_another, is_active,
    release as release_session,
};
pub use self::sessions::{SessionError, SessionWorkspace};
pub use self::skills::{
    ChainedBeforeToolCall, SKILL_TOOL_NAME, SkillCaller, SkillConfig, SkillRuntime, SkillTool,
    SkillToolGuard,
};
pub use self::tools::execution::{
    EmitSink, FinalizedToolCall, PreparedToolCall, ToolBatch, ToolRunContext, emit_message,
    execute_tool_calls, fail_truncated_tool_calls, tool_result_message,
};
