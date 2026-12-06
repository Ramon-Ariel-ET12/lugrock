//! The application's own settings file: `<config dir>/config.toml`.
//!
//! Separate from the credential store and the trust file: this file is what the
//! user *chooses* (which interface to open), the others are what the runtime
//! *needs*. Every field is optional, so a missing file means "the defaults", and
//! a broken file is reported rather than silently ignored — a typo in a setting
//! that changes which interface opens must not look like the default.
//!
//! ```toml
//! frontend = "agent-tui"     # which interface a bare `own-harness` opens
//! ```

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Settings file name inside the configuration directory.
pub const SETTINGS_FILE: &str = "config.toml";

/// What `config.toml` says.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The frontend a bare invocation opens.
    #[serde(default)]
    pub frontend: Option<String>,
}

/// Why the settings could not be used.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// The file exists but could not be read or parsed.
    #[error("{}: {message}", path.display())]
    Unreadable {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        message: String,
    },
}

impl Settings {
    /// Reads `<config dir>/config.toml`; a missing file is the defaults.
    ///
    /// # Errors
    ///
    /// Fails when the file exists but cannot be read or does not match the shape.
    pub fn load(config_dir: &Path) -> Result<Self, SettingsError> {
        let path = config_dir.join(SETTINGS_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|error| SettingsError::Unreadable {
                path,
                message: error.to_string(),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(SettingsError::Unreadable {
                path,
                message: error.to_string(),
            }),
        }
    }
}

/// Chooses the frontend to open.
///
/// Order: the `--frontend` flag, then the bare positional argument, then
/// `config.toml`, then the only registered frontend, then the first. An id
/// nothing registers is an error that names what is available — a frontend is
/// the interface, so guessing one would open something other than what was asked
/// for.
///
/// # Errors
///
/// Fails when the flag and the positional name different frontends, or when the
/// chosen id is not registered.
pub fn resolve(
    flag: Option<&str>,
    positional: Option<&str>,
    configured: Option<&str>,
    available: &[String],
) -> Result<String, String> {
    if let (Some(flag), Some(positional)) = (flag, positional)
        && flag != positional
    {
        return Err(format!(
            "`--frontend {flag}` and `{positional}` name different interfaces; pass one"
        ));
    }
    let requested = flag
        .or(positional)
        .or(configured)
        .map(str::to_string)
        .or_else(|| {
            if available.len() == 1 {
                available.first().cloned()
            } else {
                None
            }
        })
        .or_else(|| available.first().cloned());
    let Some(requested) = requested else {
        return Err("no frontend is registered".to_string());
    };
    if available.iter().any(|id| id == &requested) {
        return Ok(requested);
    }
    Err(format!(
        "unknown frontend `{requested}`; available: {}",
        if available.is_empty() {
            "none".to_string()
        } else {
            available.join(", ")
        }
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-settings-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.subsec_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_file_is_the_defaults() {
        let dir = scratch("missing");
        assert_eq!(Settings::load(&dir).unwrap(), Settings::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_frontend_is_read() {
        let dir = scratch("read");
        std::fs::write(dir.join(SETTINGS_FILE), "frontend = \"gui\"\n").unwrap();
        assert_eq!(
            Settings::load(&dir).unwrap().frontend.as_deref(),
            Some("gui")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_typo_is_an_error_not_a_default() {
        let dir = scratch("typo");
        std::fs::write(dir.join(SETTINGS_FILE), "frontened = \"gui\"\n").unwrap();
        assert!(Settings::load(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_order_is_flag_then_positional_then_file_then_the_only_one() {
        let available = vec!["agent-tui".to_string(), "gui".to_string()];
        assert_eq!(
            resolve(Some("gui"), None, Some("agent-tui"), &available).unwrap(),
            "gui"
        );
        assert_eq!(
            resolve(None, Some("gui"), Some("agent-tui"), &available).unwrap(),
            "gui"
        );
        assert_eq!(resolve(None, None, Some("gui"), &available).unwrap(), "gui");
        assert_eq!(resolve(None, None, None, &available).unwrap(), "agent-tui");
        assert_eq!(
            resolve(None, None, None, &["only".to_string()]).unwrap(),
            "only"
        );
    }

    #[test]
    fn an_unknown_frontend_names_what_exists() {
        let available = vec!["agent-tui".to_string()];
        let error = resolve(Some("gui"), None, None, &available).unwrap_err();
        assert!(error.contains("unknown frontend `gui`"), "{error}");
        assert!(error.contains("agent-tui"), "{error}");
    }

    #[test]
    fn two_different_names_in_one_invocation_are_refused() {
        let available = vec!["agent-tui".to_string(), "gui".to_string()];
        let error = resolve(Some("agent-tui"), Some("gui"), None, &available).unwrap_err();
        assert!(error.contains("different interfaces"), "{error}");
    }
}
