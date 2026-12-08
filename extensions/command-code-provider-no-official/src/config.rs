//! Extension configuration from the environment.
//!
//! Documented variables (the only ones this extension reads):
//! * `CMD_API_KEY` / `COMMAND_CODE_API_KEY` — bearer token. Optional: without
//!   one the extension still initializes, registers a provider that reports
//!   itself as not signed in, and `/login` supplies the key at run time.
//! * `CMD_ZDR` — `1` sends `x-cmd-zdr: 1` on every request.
//! * `CMD_MODELS_URL` — overrides the catalog endpoint.
//! * `CMD_MODEL` — pins a model; it must be verifiably free unless
//!   `CMD_ALLOW_PAID=1` is also set.
//! * `CMD_API_BASE` / `CMD_ALLOW_PAID` — staging base URL and the explicit
//!   paid-model opt-in (both documented in the README).

use std::path::PathBuf;

use harness_sdk::ExtensionError;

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
/// Where the official CLI keeps the credential its browser login produces.
pub const CLI_AUTH_FILE: &str = ".commandcode/auth.json";
/// Overrides the CLI credential path, for tests and unusual installations.
pub const CLI_AUTH_FILE_ENV: &str = "COMMAND_CODE_AUTH_FILE";
/// How often the browser flow looks for the credential the approval produces.
pub const BROWSER_LOGIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// How many looks that is: two minutes of waiting for the approval.
pub const BROWSER_LOGIN_ATTEMPTS: u32 = 60;
/// Commands that run the vendor's browser login, in the order they are tried.
const LOGIN_COMMANDS: &[&str] = &["command-code", "cmd", "cmdc"];

/// Starts the vendor CLI's browser login in the background.
///
/// The terminal belongs to the interface, so the child gets no stdin and its
/// output is discarded: the browser is the interaction. `false` means no CLI was
/// found, which is a configuration the caller reports instead of waiting.
pub fn start_browser_login() -> bool {
    for command in LOGIN_COMMANDS {
        let spawned = std::process::Command::new(command)
            .arg("login")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return true;
        }
    }
    false
}

/// The credential the official `cmd login` stored, when there is one.
///
/// Signing in through the vendor's own CLI is the browser flow everyone uses, and
/// it leaves a long-lived API key in a fixed place. Reading it costs nothing and
/// means a user who already ran `cmd login` does not have to paste anything.
///
/// The shape is not documented, so the reader accepts the plausible spellings and
/// a bare string, and returns `None` — never a guess — when nothing matches.
#[must_use]
pub fn cli_credential() -> Option<String> {
    cli_credential_at(&cli_credential_path()?)
}

/// The path the CLI writes to, honouring the override.
#[must_use]
pub fn cli_credential_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CLI_AUTH_FILE_ENV)
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(CLI_AUTH_FILE))
}

/// Reads a credential out of a CLI auth file.
#[must_use]
pub fn cli_credential_at(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if let Some(token) = value.as_str() {
        return non_empty(Some(token.to_string()));
    }
    for field in ["api_key", "apiKey", "key", "token", "access_token"] {
        if let Some(token) = value
            .get(field)
            .and_then(|value| value.as_str())
            .and_then(|token| non_empty(Some(token.to_string())))
        {
            return Some(token);
        }
    }
    None
}

/// Resolved configuration.
///
/// The derived `Debug` is replaced: `api_key` is a credential, and a `?config`
/// in a log line must never print it.
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    /// Bearer token. `None` is a valid configuration: the provider starts, says
    /// it is not signed in, and waits for `/login` or the environment.
    pub api_key: Option<String>,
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
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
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
    ///
    /// A missing key is not an error: it is the "not signed in" state, which
    /// `/login` changes. Anything else that is wrong with the environment is
    /// still a configuration error.
    pub fn from_env() -> Result<Self, ExtensionError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads the configuration from any lookup function.
    ///
    /// Taking the lookup as a parameter keeps the environment out of the tests
    /// (and out of `unsafe { set_var }`).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ExtensionError> {
        let read = |name: &str| non_empty(lookup(name));
        let api_key = read("CMD_API_KEY").or_else(|| read("COMMAND_CODE_API_KEY"));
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
            api_key: Some(api_key.into()),
            zdr: false,
            models_url: format!("{api_base}{MODELS_PATH}"),
            openai_base: format!("{api_base}/provider/v1"),
            anthropic_base: format!("{api_base}/provider"),
            model: None,
            allow_paid: false,
            body_limit_bytes: MAX_REQUEST_BODY_BYTES,
        }
    }

    /// The bearer token, when the configuration has one.
    #[must_use]
    pub fn key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    /// Sets the key, keeping every other setting.
    #[must_use]
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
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
