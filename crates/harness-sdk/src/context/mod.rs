//! What an extension receives during initialization.
//!
//! [`ExtensionContext`] is the only handle an extension gets. It names the
//! extension, carries composition-supplied configuration and a cancellation token,
//! and exposes registration methods only:
//!
//! ```text
//! context.register_provider(Arc<dyn Provider>)
//! context.register_tool(Arc<dyn Tool>)
//! context.register_command(Arc<dyn Command>)
//! context.register_policy(Arc<dyn ToolPolicy>)
//! context.register_skill_provider(Arc<dyn SkillProvider>)
//! context.register_modes(Arc<dyn ModeSwitcher>)
//! context.register_frontend(Arc<dyn Frontend>)
//! context.register_capability(Capability)
//! ```
//!
//! There is deliberately no accessor for runtime state or tasks.

pub use harness_core::api::{
    Capability, CapabilityKind, ExtensionConfig, ExtensionContext, ExtensionError,
    ExtensionRegistrar, PromptSectionProvider,
};
