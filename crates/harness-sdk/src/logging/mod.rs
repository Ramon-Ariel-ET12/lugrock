//! Diagnostics for an extension process.
//!
//! An extension binary's stderr is relayed by the host, so logs belong there and
//! never on stdout — stdout is the wire. [`init`] installs a stderr subscriber
//! with the `HARNESS_LOG` filter (default `info`); an extension that already
//! installs its own subscriber simply does not call it.
//!
//! The tracing macros are re-exported so an extension does not need a direct
//! `tracing` dependency to say `info!`.

use tracing_subscriber::EnvFilter;

pub use tracing::{debug, error, info, trace, warn};

/// Installs a stderr subscriber filtered by `HARNESS_LOG`.
///
/// Safe to call once per process; a second call is ignored rather than panicking,
/// because a host may have installed one already.
pub fn init() {
    let filter = EnvFilter::try_from_env("HARNESS_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}
