//! Extension configuration from the environment.
//!
//! Documented variables (the only ones this extension reads):
//! * `CMD_API_KEY` / `COMMAND_CODE_API_KEY` — bearer token.
//! * `CMD_ZDR` — `1` sends `x-cmd-zdr: 1` on every request.
//! * `CMD_MODELS_URL` — overrides the catalog endpoint.
//! * `CMD_MODEL` — pins a model; it must be verifiably free unless
//!   `CMD_ALLOW_PAID=1` is also set.
//! * `CMD_API_BASE` / `CMD_ALLOW_PAID` — staging base URL and the explicit
//!   paid-model opt-in (both documented in the README).

use harness_api::ExtensionError;

/// Default provider API host.
pub const DEFAULT_API_BASE: &str = "https://api.commandcode.ai";
/// Default catalog path, relative to the API base.
pub const MODELS_PATH: &str = "/provider/v1/models";
/// Default provider id.
pub const PROVIDER_ID: &str = "command-code";
/// Default provider display name.
pub const PROVIDER_NAME: &str = "Command Code";
/// Header that enforces zero data retention.
pub const ZDR_HEADER: &str = "x-cmd-zdr";
/// Error code the gateway answers when no ZDR upstream can serve a model.
pub const ZDR_REFUSAL_CODE: &str = "cmd_zdr_no_providers";
/// Documented request body limit (32 MiB, the same as Anthropic's API).
pub const MAX_REQUEST_BODY_BYTES: usize = 33_554_432;
/// Anthropic API version header value sent on the Messages route.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Resolved configuration.
///
/// The derived `Debug` is replaced: `api_key` is a credential, and a `?config`
/// in a log line must never print it.
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// Bearer token.
    pub api_key: String,
    /// Enforce zero-data-retention routing.
    pub zdr: bool,
    /// Catalog endpoint.
    pub models_url: String,
    /// Base URL for the OpenAI-shaped routes (`/provider/v1`).
    pub openai_base: String,
    /// Base URL for the Anthropic route (the SDK adds `/v1/messages`).
    pub anthropic_base: String,
    /// Model pinned by the user, if any.
    pub model: Option<String>,
    /// Explicit opt-in for a model that is not verifiably free.
    pub allow_paid: bool,
    /// Largest request body the extension will send.
    ///
    /// The documented limit is 32 MiB. It is a field (not only a constant) so a
    /// test can exercise the refusal without allocating 32 MiB.
    pub body_limit_bytes: usize,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("api_key", &"<redacted>")
            .field("zdr", &self.zdr)
            .field("models_url", &self.models_url)
            .field("openai_base", &self.openai_base)
            .field("anthropic_base", &self.anthropic_base)
            .field("model", &self.model)
            .field("allow_paid", &self.allow_paid)
            .field("body_limit_bytes", &self.body_limit_bytes)
            .finish()
    }
}

impl Config {
    /// Reads the configuration from the process environment.
    pub fn from_env() -> Result<Self, ExtensionError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads the configuration from any lookup function.
    ///
    /// Taking the lookup as a parameter keeps the environment out of the tests
    /// (and out of `unsafe { set_var }`).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ExtensionError> {
        let read = |name: &str| non_empty(lookup(name));
        let api_key = read("CMD_API_KEY")
            .or_else(|| read("COMMAND_CODE_API_KEY"))
            .ok_or_else(|| {
                ExtensionError::config(
                    "Command Code needs an API key: set CMD_API_KEY or COMMAND_CODE_API_KEY",
                )
            })?;
        let api_base = read("CMD_API_BASE").unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        let api_base = api_base.trim_end_matches('/').to_string();
        let models_url =
            read("CMD_MODELS_URL").unwrap_or_else(|| format!("{api_base}{MODELS_PATH}"));
        Ok(Self {
            api_key,
            zdr: read("CMD_ZDR").as_deref() == Some("1"),
            models_url,
            openai_base: format!("{api_base}/provider/v1"),
            anthropic_base: format!("{api_base}/provider"),
            model: read("CMD_MODEL"),
            allow_paid: read("CMD_ALLOW_PAID").as_deref() == Some("1"),
            body_limit_bytes: MAX_REQUEST_BODY_BYTES,
        })
    }

    /// Builds a configuration explicitly, for tests and embedding.
    #[must_use]
    pub fn new(api_key: impl Into<String>, api_base: impl Into<String>) -> Self {
        let api_base = api_base.into();
        let api_base = api_base.trim_end_matches('/').to_string();
        Self {
            api_key: api_key.into(),
            zdr: false,
            models_url: format!("{api_base}{MODELS_PATH}"),
            openai_base: format!("{api_base}/provider/v1"),
            anthropic_base: format!("{api_base}/provider"),
            model: None,
            allow_paid: false,
            body_limit_bytes: MAX_REQUEST_BODY_BYTES,
        }
    }

    /// The ZDR header value, when ZDR is enabled.
    #[must_use]
    pub fn zdr_header(&self) -> Option<(&'static str, &'static str)> {
        self.zdr.then_some((ZDR_HEADER, "1"))
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}
