//! Turning a package directory into an executable: manifest validation, a
//! content fingerprint that includes the toolchain, the trust store, and the
//! build cache.
//!
//! A package is only ever reused for the exact sources it was built from, a user
//! package must be approved before its code runs, and compiling happens in a copy
//! under the cache so the package directory itself is never written.

pub mod build;
pub mod fingerprint;
pub mod manifest;
pub mod trust;

pub use self::build::{BuildError, Builder, Prepared};
pub use self::fingerprint::Fingerprint;
pub use self::manifest::{Manifest, ManifestError, Origin, Permission, Source};
pub use self::trust::{TrustError, TrustStore};
