//! The package lifecycle: discovery, preparation, hosting and reload of an
//! extension set, plus the provider host that turns packages into ordinary
//! providers.
//!
//! [`runtime::ExtensionRuntime`] owns the on-disk view (`PackageState`,
//! readiness, trust). [`provider_host::ProviderHost`] is the extension the
//! composition layer registers; on every initialize it re-reads both roots, so
//! `/reload` means the same thing for a package as for a linked-in extension.

pub mod provider_host;
pub mod runtime;

pub use self::provider_host::ProviderHost;
pub use self::runtime::{ExtensionRuntime, PackageState, Readiness, TrustThenBuild};
