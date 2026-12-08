//! Writing an extension: the trait, its manifest, the lifecycle states, and the
//! process wire.
//!
//! Two shapes are supported and both use this module:
//!
//! * **linked in** — the composition binary registers the extension object;
//! * **a package** — a standalone program speaks the wire on stdin/stdout. The
//!   program calls [`serve`] with its [`ExtensionIdentity`] and a [`Provider`].
//!
//! ```text
//! harness_sdk::extension::serve(identity, provider).await
//! ```
//!
//! The wire is one JSON object per line, versioned by [`API_VERSION`]; no Rust
//! layout crosses it, so a package may be written in any language.

pub use harness_core::api::{
    API_VERSION, ExtensionError, ExtensionManifest, ExtensionStage, ExtensionState, Frontend,
    FrontendError, FrontendManifest, HarnessExtension, PromptSectionProvider, ReloadReport,
};
pub use harness_core::api::{
    Capability, CapabilityKind, ExtensionConfig, ExtensionContext, ExtensionRegistrar,
};

/// The process wire and the host-side types it shares.
pub use harness_core::extensions::protocol::{
    ExtensionIdentity, Frame, FrameError, ProviderState, ServeError, serve, serve_with_api,
};

/// Re-exported for an extension that wants to inspect the selected model.
pub use harness_core::api::{ModelId, Provider, ProviderId, ProviderMetadata};

/// The current contract version, as the wire reports it.
pub use harness_core::api::API_VERSION as CONTRACT_VERSION;
