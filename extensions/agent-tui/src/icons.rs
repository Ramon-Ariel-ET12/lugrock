//! Glyph packs.
//!
//! The default pack uses Nerd Font glyphs (Font Awesome's block plus a few
//! Material Design icons), which is what a Nerd Font terminal renders. Set
//! `HARNESS_ICONS=ascii` — or `--icons ascii` — on a terminal without one: every
//! glyph then degrades to a plain, single-width character instead of a tofu box.

use std::fmt;

/// A glyph slot the interface can draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    /// The application itself.
    App,
    /// A user message.
    User,
    /// An agent message.
    Agent,
    /// Reasoning / streaming indicator.
    Thinking,
    /// A tool call.
    Tool,
    /// A tool result or attachment summary.
    Result,
    /// A failure.
    Error,
    /// A slash command.
    Command,
    /// A success.
    Check,
    /// A directory.
    Folder,
    /// A file.
    File,
    /// An informational notice.
    Note,
    /// Idle status.
    StatusIdle,
    /// Streaming status.
    StatusStreaming,
    /// Executing tools status.
    StatusTools,
    /// Error status.
    StatusError,
    /// Input tokens.
    Input,
    /// Output tokens.
    Output,
    /// Cache read tokens.
    CacheRead,
    /// Cache write tokens.
    CacheWrite,
    /// Total tokens.
    Total,
    /// Context window.
    Context,
    /// Estimated cost.
    Cost,
    /// Account credits.
    Credits,
    /// Provider.
    Provider,
    /// Model.
    Model,
    /// Queued messages.
    Queued,
    /// Working directory.
    Cwd,
    /// Keyboard / key hints.
    Keys,
}

/// Which glyph set the interface draws with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconPack {
    /// Nerd Font glyphs.
    #[default]
    Nerd,
    /// Plain characters, for terminals without a patched font.
    Ascii,
}

impl IconPack {
    /// Stable identifier, for cache keying and `--icons`.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Nerd => "nerd",
            Self::Ascii => "ascii",
        }
    }

    /// Reads `HARNESS_ICONS` (`nerd`, `ascii`); defaults to Nerd.
    #[must_use]
    pub fn from_env() -> Self {
        std::env::var("HARNESS_ICONS")
            .ok()
            .and_then(|value| Self::from_name(&value))
            .unwrap_or_default()
    }

    /// Parses a pack name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "nerd" | "nerdfont" | "nerd-font" => Some(Self::Nerd),
            "ascii" | "plain" | "none" => Some(Self::Ascii),
            _ => None,
        }
    }

    /// The glyph for one slot.
    #[must_use]
    pub fn of(self, icon: Icon) -> &'static str {
        match self {
            Self::Nerd => nerd(icon),
            Self::Ascii => ascii(icon),
        }
    }
}

impl fmt::Display for IconPack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nerd => "nerd",
            Self::Ascii => "ascii",
        })
    }
}

#[allow(clippy::match_same_arms)]
fn nerd(icon: Icon) -> &'static str {
    match icon {
        Icon::App => "\u{f120}",             // terminal
        Icon::User => "\u{f007}",            // user
        Icon::Agent => "\u{f06a9}",          // robot
        Icon::Thinking => "\u{f0eb}",        // lightbulb
        Icon::Tool => "\u{f0ad}",            // wrench
        Icon::Result => "\u{f105}",          // angle-right
        Icon::Error => "\u{f00d}",           // times
        Icon::Command => "\u{f054}",         // chevron-right
        Icon::Check => "\u{f00c}",           // check
        Icon::Folder => "\u{f07b}",          // folder
        Icon::File => "\u{f15b}",            // file
        Icon::Note => "\u{f05a}",            // info-circle
        Icon::StatusIdle => "\u{f111}",      // circle
        Icon::StatusStreaming => "\u{f0e7}", // bolt
        Icon::StatusTools => "\u{f0ad}",     // wrench
        Icon::StatusError => "\u{f00d}",     // times
        Icon::Input => "\u{f090}",           // sign-in
        Icon::Output => "\u{f08b}",          // sign-out
        Icon::CacheRead => "\u{f021}",       // refresh
        Icon::CacheWrite => "\u{f0c7}",      // save
        Icon::Total => "\u{f080}",           // bar-chart
        Icon::Context => "\u{f1c0}",         // database
        Icon::Cost => "\u{f155}",            // dollar
        Icon::Credits => "\u{f09d}",         // credit-card
        Icon::Provider => "\u{f0ac}",        // globe
        Icon::Model => "\u{f0d0}",           // magic wand
        Icon::Queued => "\u{f017}",          // clock
        Icon::Cwd => "\u{f07c}",             // folder-open
        Icon::Keys => "\u{f11c}",            // keyboard
    }
}

#[allow(clippy::match_same_arms)]
fn ascii(icon: Icon) -> &'static str {
    match icon {
        Icon::App => ">",
        Icon::User => ">",
        Icon::Agent => "*",
        Icon::Thinking => "~",
        Icon::Tool => "+",
        Icon::Result => "|",
        Icon::Error => "x",
        Icon::Command => ">",
        Icon::Check => "v",
        Icon::Folder => "d",
        Icon::File => "f",
        Icon::Note => "-",
        Icon::StatusIdle => ".",
        Icon::StatusStreaming => ">",
        Icon::StatusTools => "+",
        Icon::StatusError => "x",
        Icon::Input => "<",
        Icon::Output => ">",
        Icon::CacheRead => "r",
        Icon::CacheWrite => "w",
        Icon::Total => "#",
        Icon::Context => "c",
        Icon::Cost => "$",
        Icon::Credits => "$",
        Icon::Provider => "p",
        Icon::Model => "m",
        Icon::Queued => "q",
        Icon::Cwd => "~",
        Icon::Keys => "k",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_names_parse_and_default_to_nerd() {
        assert_eq!(IconPack::from_name("nerd"), Some(IconPack::Nerd));
        assert_eq!(IconPack::from_name("NERD-FONT"), Some(IconPack::Nerd));
        assert_eq!(IconPack::from_name("ascii"), Some(IconPack::Ascii));
        assert_eq!(IconPack::from_name("plain"), Some(IconPack::Ascii));
        assert_eq!(IconPack::from_name("emoji"), None);
        assert_eq!(IconPack::default(), IconPack::Nerd);
    }

    #[test]
    fn every_slot_has_a_single_width_ascii_glyph() {
        for icon in [
            Icon::App,
            Icon::User,
            Icon::Agent,
            Icon::Thinking,
            Icon::Tool,
            Icon::Result,
            Icon::Error,
            Icon::Check,
            Icon::Folder,
            Icon::File,
            Icon::Note,
            Icon::StatusIdle,
            Icon::StatusStreaming,
            Icon::StatusTools,
            Icon::StatusError,
            Icon::Input,
            Icon::Output,
            Icon::CacheRead,
            Icon::CacheWrite,
            Icon::Total,
            Icon::Context,
            Icon::Cost,
            Icon::Credits,
            Icon::Provider,
            Icon::Model,
            Icon::Queued,
            Icon::Cwd,
            Icon::Keys,
            Icon::Command,
        ] {
            let glyph = IconPack::Ascii.of(icon);
            assert_eq!(glyph.chars().count(), 1, "{icon:?} should be one character");
            assert!(glyph.is_ascii(), "{icon:?} should be plain ASCII");
            assert!(!IconPack::Nerd.of(icon).is_empty());
        }
    }
}
