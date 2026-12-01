//! Agent Skills: discovery, activation, resources and the model-facing tool.
//!
//! The contract (names, metadata, descriptors, argument rendering, errors) lives
//! in `harness-api`. This module owns the filesystem work and the runtime state:
//!
//! - [`discovery`] reads packages without loading their bodies,
//! - [`registry::SkillRuntime`] holds the index, the activation state and the
//!   context budget,
//! - [`tool::SkillTool`] is the model's door (list, load, read),
//! - [`guard::SkillToolGuard`] enforces `allowed-tools` when enabled.
//!
//! Nothing here runs a bundled script: scripts are files the model may reach
//! through the shell tool, under the same hooks, timeouts and cancellation as
//! any other command.

pub mod discovery;
pub mod frontmatter;
pub mod guard;
pub mod registry;
pub mod tool;

pub use discovery::{Discovery, discover, metadata_from_fields};
pub use guard::{ChainedBeforeToolCall, SkillToolGuard};
pub use registry::{SkillCaller, SkillConfig, SkillRuntime, resolve_path};
pub use tool::{SKILL_TOOL_NAME, SkillTool};
