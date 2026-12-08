//! Composition-supplied configuration.
//!
//! [`ExtensionConfig`] is a typed bag of values the composition layer hands an
//! extension at initialization — a model preference, a base URL, a feature
//! switch. It is deliberately separate from the process environment: an
//! extension that reads configuration goes through this seam first, and falls
//! back to its documented environment variables only when the value is absent.
//!
//! ```no_run
//! # use harness_sdk::config::ExtensionConfig;
//! # fn demo(config: &ExtensionConfig) {
//! let base = config.get_str("base_url").unwrap_or("https://api.example");
//! let retries = config.get_u64("retries").unwrap_or(2);
//! # }
//! ```

pub use harness_core::api::{ExtensionConfig, InstallScope};
