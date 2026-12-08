//! The application's view of the discovered extensions.
//!
//! Discovery is shared between the startup path (`--list-extensions`), the
//! `/extensions` command and the host that spawns a package, so all three answer
//! from one place and a second user root added here reaches every caller.

use std::path::PathBuf;
use std::sync::Arc;

use harness_core::extensions::discovery::Roots;
use harness_core::extensions::{ExtensionRuntime, PackageState};

/// Builds the runtime, adding any `--extension-dir` roots.
///
/// The flag is a development seam: a package found there is treated as the
/// user's own, so it needs approval before it compiles. Being named on the
/// command line is not a reason to trust it more than one in the configuration
/// directory.
#[must_use]
pub fn runtime(mut roots: Roots, extra: &[PathBuf]) -> Arc<ExtensionRuntime> {
    roots.extra = extra.to_vec();
    Arc::new(ExtensionRuntime::load(roots))
}

/// One line per package, for the `/extensions` notice.
#[must_use]
pub fn rows(packages: &[PackageState]) -> Vec<String> {
    packages
        .iter()
        .map(|state| {
            format!(
                "{} {} · {} · {}",
                state.manifest.id,
                state.manifest.version,
                state.manifest.source.as_str(),
                state.readiness.as_str()
            )
        })
        .collect()
}
