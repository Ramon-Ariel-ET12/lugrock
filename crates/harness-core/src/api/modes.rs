//! Modes: a named operating profile an interface can show and switch.
//!
//! A mode is *presentation and policy together*: the extension owns what each
//! mode means (which tool calls pass, what the sandbox does), and the runtime
//! only knows that there is a list of them, which one is active, and how to
//! switch. That keeps a frontend able to render "Mode: plan · shift+tab" and a
//! slash command able to offer a picker without either of them naming an
//! extension.
//!
//! An extension contributes its modes with
//! [`crate::api::ExtensionContext::register_modes`]; a frontend reads them through
//! [`crate::api::FrontendApi::modes`].

use serde::{Deserialize, Serialize};

use crate::api::error::HarnessError;

/// One mode an extension offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeInfo {
    /// Stable identifier the switch carries (`plan`).
    pub id: String,
    /// Text the user reads as the mode's name.
    pub name: String,
    /// One line saying what the mode does.
    #[serde(default)]
    pub description: String,
}

impl ModeInfo {
    /// A mode with a name and no description.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: String::new(),
        }
    }

    /// Adds the one-line description.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

/// What an extension implements to offer modes.
///
/// The methods are synchronous on purpose: a mode is in-memory state (which
/// rules apply right now), so reading or switching one must not be able to block
/// the interface behind an I/O round trip.
pub trait ModeSwitcher: Send + Sync + 'static {
    /// Identifier of the provider, used to tell two switchers apart.
    fn id(&self) -> &str;

    /// Every mode this provider offers, in presentation order.
    fn modes(&self) -> Vec<ModeInfo>;

    /// The mode currently in effect, when there is one.
    fn active(&self) -> Option<ModeInfo>;

    /// Switches to `id`, returning the mode now in effect.
    ///
    /// # Errors
    ///
    /// Returns an error when the mode is unknown or cannot be applied; the
    /// active mode is unchanged in that case.
    fn switch(&self, id: &str) -> Result<ModeInfo, HarnessError>;
}
