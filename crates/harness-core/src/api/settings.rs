//! Application settings: the values the user chooses, as opposed to the runtime
//! configuration a composition layer computes.
//!
//! A setting is persisted next to the rest of the user's state
//! (`<config dir>/config.toml`) and edited through `/settings`, which uses the
//! ordinary interaction contract. The runtime applies the settings it can apply
//! live (the reasoning level, the model, compaction) and reports the ones that
//! take effect on the next start (the interface chosen for a bare invocation).
//!
//! The type is data only. Loading and writing the file is the engine's
//! [`crate::config::SettingsStore`]; a frontend never touches the file directly.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::api::model::ModelId;
use crate::api::thinking::ThinkingLevel;

/// A value an interface can offer for one setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    /// Free text.
    Text,
    /// A boolean.
    Bool,
    /// One of a fixed set of values.
    Choice(&'static [&'static str]),
}

/// One setting as the `/settings` picker shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingEntry {
    /// Stable key used by `/settings <key> <value>`.
    pub key: &'static str,
    /// Label an interface shows.
    pub label: &'static str,
    /// One line explaining it.
    pub description: &'static str,
    /// Current value, already rendered.
    pub value: String,
    /// What the user may enter.
    pub kind: SettingKind,
    /// True when the value only takes effect on the next start.
    pub restart: bool,
}

/// The user's chosen settings.
///
/// Every field is optional so a missing file (or a missing key) means "use the
/// default", and a broken file is reported rather than silently ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The frontend a bare invocation opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontend: Option<String>,
    /// The model to select at startup, as `provider/model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// The reasoning level to request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    /// Whether automatic context compaction is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<bool>,
    /// Compact when the request reaches this share of the model's input limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_threshold_percent: Option<u8>,
    /// Share of the context window kept verbatim as recent messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_keep_percent: Option<u8>,
}

/// Keys the `/settings` picker knows, in display order.
pub const SETTING_KEYS: [&str; 6] = [
    "frontend",
    "model",
    "thinking",
    "compaction",
    "compaction_threshold_percent",
    "compaction_keep_percent",
];

/// One setting could not be parsed or applied.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    /// The key is not a known setting.
    #[error("unknown setting `{key}`; known: {}", SETTING_KEYS.join(", "))]
    Unknown {
        /// The key the caller asked for.
        key: String,
    },
    /// The value is not valid for that setting.
    #[error("`{key}`: {reason}")]
    Invalid {
        /// The setting.
        key: String,
        /// What is wrong with the value.
        reason: String,
    },
}

impl fmt::Display for SettingKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text => f.write_str("text"),
            Self::Bool => f.write_str("true or false"),
            Self::Choice(values) => f.write_str(&values.join(", ")),
        }
    }
}

impl Settings {
    /// Every setting with its current, rendered value.
    #[must_use]
    pub fn entries(&self) -> Vec<SettingEntry> {
        let maybe = |value: Option<String>| value.unwrap_or_else(|| "unset".to_string());
        vec![
            SettingEntry {
                key: "frontend",
                label: "Interface",
                description: "The frontend a bare `own-harness` opens.",
                value: maybe(self.frontend.clone()),
                kind: SettingKind::Text,
                restart: true,
            },
            SettingEntry {
                key: "model",
                label: "Model",
                description: "The model selected at startup, as `provider/model`.",
                value: maybe(self.model.as_ref().map(ToString::to_string)),
                kind: SettingKind::Text,
                restart: false,
            },
            SettingEntry {
                key: "thinking",
                label: "Reasoning level",
                description: "How much reasoning to request from the model.",
                value: maybe(self.thinking.map(|level| level.as_str().to_string())),
                kind: SettingKind::Choice(&[
                    "off", "minimal", "low", "medium", "high", "xhigh", "max",
                ]),
                restart: false,
            },
            SettingEntry {
                key: "compaction",
                label: "Automatic compaction",
                description: "Summarize older turns when the context fills up.",
                value: maybe(self.compaction.map(|on| on.to_string())),
                kind: SettingKind::Bool,
                restart: false,
            },
            SettingEntry {
                key: "compaction_threshold_percent",
                label: "Compaction threshold",
                description: "Percent of the input limit at which compaction runs.",
                value: maybe(self.compaction_threshold_percent.map(|n| n.to_string())),
                kind: SettingKind::Text,
                restart: false,
            },
            SettingEntry {
                key: "compaction_keep_percent",
                label: "Compaction recent share",
                description: "Percent of the window kept verbatim after compaction.",
                value: maybe(self.compaction_keep_percent.map(|n| n.to_string())),
                kind: SettingKind::Text,
                restart: false,
            },
        ]
    }

    /// Applies one `key = value` change, returning the updated settings.
    ///
    /// A blank value clears the setting (back to the default).
    ///
    /// # Errors
    ///
    /// Fails on an unknown key or a value the setting cannot take.
    pub fn apply(mut self, key: &str, value: &str) -> Result<Self, SettingError> {
        let value = value.trim();
        let clear = value.is_empty();
        match key {
            "frontend" => self.frontend = (!clear).then(|| value.to_string()),
            "model" => {
                self.model = if clear {
                    None
                } else {
                    Some(ModelId::parse(value).ok_or_else(|| SettingError::Invalid {
                        key: key.to_string(),
                        reason: format!("`{value}` is not a `provider/model` id"),
                    })?)
                };
            }
            "thinking" => {
                self.thinking =
                    if clear {
                        None
                    } else {
                        Some(value.parse::<ThinkingLevel>().map_err(|()| {
                            SettingError::Invalid {
                                key: key.to_string(),
                                reason: format!(
                                    "`{value}` is not a level ({})",
                                    "off, minimal, low, medium, high, xhigh, max"
                                ),
                            }
                        })?)
                    };
            }
            "compaction" => {
                self.compaction = if clear {
                    None
                } else {
                    Some(match value.to_ascii_lowercase().as_str() {
                        "true" | "on" | "yes" | "1" => true,
                        "false" | "off" | "no" | "0" => false,
                        _ => {
                            return Err(SettingError::Invalid {
                                key: key.to_string(),
                                reason: format!("`{value}` is not true or false"),
                            });
                        }
                    })
                };
            }
            "compaction_threshold_percent" => {
                self.compaction_threshold_percent =
                    (!clear).then(|| parse_percent(key, value)).transpose()?;
            }
            "compaction_keep_percent" => {
                self.compaction_keep_percent =
                    (!clear).then(|| parse_percent(key, value)).transpose()?;
            }
            other => {
                return Err(SettingError::Unknown {
                    key: other.to_string(),
                });
            }
        }
        Ok(self)
    }
}

fn parse_percent(key: &str, value: &str) -> Result<u8, SettingError> {
    let parsed = value.parse::<u8>().map_err(|_| SettingError::Invalid {
        key: key.to_string(),
        reason: format!("`{value}` is not a percentage"),
    })?;
    if parsed == 0 || parsed > 100 {
        return Err(SettingError::Invalid {
            key: key.to_string(),
            reason: format!("{parsed} is not between 1 and 100"),
        });
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_round_trips_through_apply() {
        let settings = Settings::default();
        for entry in settings.entries() {
            assert!(SETTING_KEYS.contains(&entry.key));
        }
    }

    #[test]
    fn unknown_keys_and_bad_values_are_refused() {
        let settings = Settings::default();
        assert!(matches!(
            settings.clone().apply("nope", "x"),
            Err(SettingError::Unknown { .. })
        ));
        assert!(matches!(
            settings.clone().apply("thinking", "sideways"),
            Err(SettingError::Invalid { .. })
        ));
        assert!(matches!(
            settings.clone().apply("model", "not-a-model"),
            Err(SettingError::Invalid { .. })
        ));
        assert!(matches!(
            settings.clone().apply("compaction_threshold_percent", "0"),
            Err(SettingError::Invalid { .. })
        ));
    }

    #[test]
    fn a_blank_value_clears_the_setting() {
        let settings = Settings {
            thinking: Some(ThinkingLevel::High),
            ..Settings::default()
        };
        let cleared = settings.apply("thinking", "").expect("clears");
        assert_eq!(cleared.thinking, None);
    }

    #[test]
    fn hyphenated_levels_parse() {
        let settings = Settings::default()
            .apply("thinking", "xhigh")
            .expect("level");
        assert_eq!(settings.thinking, Some(ThinkingLevel::XHigh));
    }
}
