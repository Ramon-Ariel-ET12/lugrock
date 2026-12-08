//! Extension packages: what a package is, where it lives, and how it becomes an
//! executable.
//!
//! Extensions are not linked into the binary. A package is a directory with a
//! `manifest.toml` and either a crate to compile or an executable to run; this
//! module discovers packages in both roots, validates them against the contract
//! version, and builds sources into a cache the user owns. Nothing here knows a
//! concrete extension: the directories, the manifest shape and the protocol are
//! the whole vocabulary.
//!
//! The package lifecycle and the wire are engine concerns: the runtime is the
//! only thing that hosts a package, so both live here rather than in crates of
//! their own.
//!
//! **Reloading** re-runs the whole lifecycle — shutdown in reverse order, release
//! the capabilities, discover, initialize, register — and re-resolves the model
//! from the fresh catalogs. It is a lifecycle reload, not a code reload. The
//! operation lives on the runtime facade
//! ([`crate::runtime::harness::Harness::reload_extensions`]) so a frontend calls
//! it once and receives one [`crate::api::ReloadReport`]; discovery and the
//! provider host above are what make a newly installed package appear.

pub mod discovery;
pub mod host;
pub mod lifecycle;
pub mod loading;
pub mod protocol;

pub use self::discovery::{Diagnostic, Discovery, Roots, Severity, discover};
pub use self::host::{ExtensionHost, Registrar};
pub use self::lifecycle::provider_host::ProviderHost;
pub use self::lifecycle::runtime::{ExtensionRuntime, PackageState, Readiness, TrustThenBuild};
pub use self::loading::build::{BuildError, Builder, Prepared};
pub use self::loading::fingerprint::Fingerprint;
pub use self::loading::manifest::{Manifest, ManifestError, Origin, Permission, Source};
pub use self::loading::trust::{TrustError, TrustStore};
pub use self::protocol::host::{HostError, ProcessExtension};
pub use self::protocol::{
    AuthMethodDescriptor, Call, CallReply, CapabilityDescriptor, ExtensionIdentity, Frame,
    FrameError, ProviderState, Reject, Reply, Request, ServeError, WireError, read_frame, serve,
    serve_on_api, serve_with_api, write_frame,
};
