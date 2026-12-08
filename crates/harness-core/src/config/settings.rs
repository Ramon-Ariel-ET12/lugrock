//! Reading and writing `<config dir>/config.toml`.
//!
//! The file is the user's own choices, not the runtime's computed configuration.
//! A missing file means the defaults; a file that exists but cannot be parsed is
//! an error, never a silent fallback — a typo in a setting that changes which
//! interface opens must not look like the default.
//!
//! Writes are atomic and user-only, so a crash leaves the previous file or the
//! new one.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::api::settings::{SettingError, Settings};

/// File name inside the configuration directory.
pub const SETTINGS_FILE: &str = "config.toml";

/// Why the settings file could not be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    /// The file exists but could not be read or parsed.
    #[error("{}: {message}", path.display())]
    Unreadable {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        message: String,
    },
    /// The file could not be written.
    #[error("{}: {message}", path.display())]
    Unwritable {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        message: String,
    },
    /// One setting value is invalid.
    #[error(transparent)]
    Invalid(#[from] SettingError),
}

/// The settings file, cached in memory.
#[derive(Debug)]
pub struct SettingsStore {
    path: Option<PathBuf>,
    settings: RwLock<Settings>,
}

impl SettingsStore {
    /// A store over one directory (the file is `<dir>/config.toml`).
    ///
    /// # Errors
    ///
    /// Fails when the file exists and cannot be parsed.
    pub fn open(config_dir: &Path) -> Result<Self, SettingsError> {
        Self::at(config_dir.join(SETTINGS_FILE))
    }

    /// A store over one explicit file path.
    ///
    /// # Errors
    ///
    /// Fails when the file exists and cannot be parsed.
    pub fn at(path: PathBuf) -> Result<Self, SettingsError> {
        let settings = read_settings(&path)?;
        Ok(Self {
            path: Some(path),
            settings: RwLock::new(settings),
        })
    }

    /// An in-memory store, for a harness started without a config directory.
    #[must_use]
    pub fn memory() -> Self {
        Self {
            path: None,
            settings: RwLock::new(Settings::default()),
        }
    }

    /// The file this store writes, when it has one.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The current settings.
    #[must_use]
    pub fn settings(&self) -> Settings {
        self.settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Applies one change and writes the file.
    ///
    /// # Errors
    ///
    /// Fails on an invalid value or when the file cannot be written.
    pub fn update(&self, key: &str, value: &str) -> Result<Settings, SettingsError> {
        let mut guard = self
            .settings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let updated = guard.clone().apply(key, value)?;
        if let Some(path) = &self.path {
            write_settings(path, &updated)?;
        }
        *guard = updated.clone();
        Ok(updated)
    }
}

fn read_settings(path: &Path) -> Result<Settings, SettingsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|error| SettingsError::Unreadable {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(error) => Err(SettingsError::Unreadable {
            path: path.to_path_buf(),
            message: error.to_string(),
        }),
    }
}

fn write_settings(path: &Path, settings: &Settings) -> Result<(), SettingsError> {
    let text = toml::to_string_pretty(settings).map_err(|error| SettingsError::Unwritable {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        crate::storage::create_private_dir(parent).map_err(|message| {
            SettingsError::Unwritable {
                path: path.to_path_buf(),
                message,
            }
        })?;
    }
    crate::storage::write_atomic(path, text.as_bytes()).map_err(|message| {
        SettingsError::Unwritable {
            path: path.to_path_buf(),
            message,
        }
    })
}

/// Chooses the frontend to open.
///
/// Order: the `--frontend` flag, then the bare positional argument, then the
/// setting, then the only registered frontend, then the first. An id nothing
/// registers is an error that names what is available — a frontend is the
/// interface, so guessing one would open something other than what was asked for.
///
/// # Errors
///
/// Fails when the flag and the positional name differ, or when the chosen id is
/// not registered.
pub fn resolve_frontend(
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
            crate::api::now_millis()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_file_is_the_defaults() {
        let dir = scratch("missing");
        let store = SettingsStore::open(&dir).expect("defaults");
        assert_eq!(store.settings(), Settings::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_change_is_persisted_and_read_back() {
        let dir = scratch("roundtrip");
        let store = SettingsStore::open(&dir).expect("store");
        store.update("thinking", "high").expect("write");
        let reopened = SettingsStore::open(&dir).expect("reopen");
        assert_eq!(
            reopened.settings().thinking,
            Some(crate::api::ThinkingLevel::High)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_typo_is_an_error_not_a_default() {
        let dir = scratch("typo");
        std::fs::write(dir.join(SETTINGS_FILE), "frontened = \"gui\"\n").unwrap();
        assert!(SettingsStore::open(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_frontend_order_is_flag_then_positional_then_file_then_the_only_one() {
        let available = vec!["terminal".to_string(), "gui".to_string()];
        assert_eq!(
            resolve_frontend(Some("gui"), None, Some("terminal"), &available).unwrap(),
            "gui"
        );
        assert_eq!(
            resolve_frontend(None, Some("gui"), Some("terminal"), &available).unwrap(),
            "gui"
        );
        assert_eq!(
            resolve_frontend(None, None, Some("gui"), &available).unwrap(),
            "gui"
        );
        assert_eq!(
            resolve_frontend(None, None, None, &available).unwrap(),
            "terminal"
        );
        assert_eq!(
            resolve_frontend(None, None, None, &["only".to_string()]).unwrap(),
            "only"
        );
    }

    #[test]
    fn an_unknown_frontend_names_what_exists() {
        let available = vec!["terminal".to_string()];
        let error = resolve_frontend(Some("gui"), None, None, &available).unwrap_err();
        assert!(error.contains("unknown frontend `gui`"), "{error}");
        assert!(error.contains("terminal"), "{error}");
    }
}
