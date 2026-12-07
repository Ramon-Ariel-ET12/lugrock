//! Extension packages: what a package is, where it lives, and how it becomes an
//! executable.
//!
//! Extensions are not linked into the binary. A package is a directory with a
//! `manifest.toml` and either a crate to compile or an executable to run; this
//! crate discovers packages in both roots, validates them against the contract
//! version, and builds sources into a cache the user owns. Nothing here knows a
//! concrete extension: the directories, the manifest shape and the protocol are
//! the whole vocabulary.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod build;
pub mod discovery;
pub mod fingerprint;
pub mod host;
pub mod manifest;
pub mod provider_host;
pub mod runtime;
pub mod trust;

pub use build::{BuildError, Builder, Prepared};
pub use discovery::{Diagnostic, Discovery, Roots, Severity, discover};
pub use fingerprint::Fingerprint;
pub use host::{HostError, ProcessExtension};
pub use manifest::{Manifest, ManifestError, Origin, Permission, Source};
pub use provider_host::ProviderHost;
pub use runtime::{ExtensionRuntime, PackageState, Readiness, TrustThenBuild};
pub use trust::{TrustError, TrustStore};
