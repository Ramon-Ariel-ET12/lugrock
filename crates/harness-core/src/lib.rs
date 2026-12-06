//! Rust agent harness runtime.
//!
//! The runtime owns one transcript, one agent loop and one extension host. It
//! depends only on `harness-api`, never on a provider or a user interface: both
//! arrive as extensions, and a harness with no extension at all is a supported
//! configuration.

#![forbid(unsafe_code)]

pub mod commands;
pub mod compaction;
mod context_dump;
mod event_bus;
mod extension;
mod harness;
mod interaction;
mod policy;
mod queue;
mod registry;
pub mod session;
pub mod session_name;
pub mod skills;
mod state;
mod tools;

#[path = "loop.rs"]
mod agent_loop;

pub use commands::{
    CompactCommand, ContextCommand, ReloadCommand, SkillsCommand, ToolsCommand, builtin_commands,
};
pub use compaction::{CompactionPlan, SUMMARY_INSTRUCTIONS, plan, summary_request};
pub use context_dump::request_markdown;
pub use event_bus::EventBus;
pub use extension::{ExtensionHost, Registrar};
pub use harness::{AgentHandle, DEFAULT_SYSTEM_PROMPT, Harness, HarnessBuilder, HarnessConfig};
pub use harness_api::{ActiveSession, SessionMeta};
pub use interaction::{InteractionHub, InteractionSupport};
pub use policy::{GateOutcome, PolicyGate, SessionError, SessionWorkspace};
pub use queue::PendingQueue;
pub use registry::{ProviderRegistry, RegisteredProvider};
pub use session::{
    SessionFile, SessionStore, claim as claim_session, held_by_another, is_active,
    release as release_session,
};
pub use session_name::{SESSION_NAME_TOOL_NAME, SessionNameTool, SessionNamer};
pub use skills::{
    ChainedBeforeToolCall, SKILL_TOOL_NAME, SkillCaller, SkillConfig, SkillRuntime, SkillTool,
    SkillToolGuard,
};
pub use tools::{
    EmitSink, FinalizedToolCall, PreparedToolCall, ToolBatch, ToolRunContext, emit_message,
    execute_tool_calls, fail_truncated_tool_calls, tool_result_message,
};

/// The agent runtime, for embedding a loop without the harness facade.
pub use agent_loop::{Agent, RuntimeSettings};

/// Re-export of the public contract, so downstream crates only need one import.
pub use harness_api as api;
