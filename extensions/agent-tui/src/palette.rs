//! Semantic color palette.
//!
//! A palette is a flat map of **open role names** to colors, not a struct with a
//! fixed set of fields: a theme can define `tool.read`, `diff.added` or any role
//! it invents, and the interface asks for roles by name.
//!
//! Lookups walk a dotted fallback chain, so a palette only has to define what it
//! wants to differ: asking for `tool.read` resolves `tool.read` → `tool` → `text`.
//! That is what keeps this extensible — one `tool` color already styles every
//! tool, and a theme can still single out `tool.bash`.
//!
//! Themes are not loaded from disk yet. The seam for them is
//! [`ColorPalette::with_overrides`], which takes role→color strings (exactly what
//! a `settings/themes/<name>` file will parse into) and reports the ones it could
//! not understand.

use std::collections::BTreeMap;
use std::fmt;

use ratatui::style::Color;

/// Well-known role names.
///
/// Nothing enforces this list: `color()` accepts any string. These constants are
/// the vocabulary the interface itself uses, and the names a theme would write.
pub mod role {
    /// Default text.
    pub const TEXT: &str = "text";
    /// Primary emphasis: user messages, focus, tool call names.
    pub const PRIMARY: &str = "primary";
    /// Secondary emphasis: provider/model, attachments, secondary text.
    pub const SECONDARY: &str = "secondary";
    /// Accent for chrome: section headers, spinner, rules-ish highlights.
    pub const ACCENT: &str = "accent";
    /// De-emphasized text: reasoning, hints, tool output.
    pub const MUTED: &str = "muted";
    /// Rules and borders.
    pub const BORDER: &str = "border";
    /// Background behind a block the model never sees (reasoning, chips,
    /// notices, local failures). A fill, not a text color.
    pub const PANEL: &str = "panel";
    /// Success.
    pub const SUCCESS: &str = "success";
    /// Warning: unavailable metrics, unknown pricing.
    pub const WARN: &str = "warn";
    /// Informational notices.
    pub const INFO: &str = "info";
    /// Errors the user can retry from.
    pub const ERROR: &str = "error";
    /// Failures that need attention: a broken extension, a failed run.
    pub const CRITICAL: &str = "critical";
    /// A user message.
    pub const USER: &str = "user";
    /// An agent message.
    pub const AGENT: &str = "agent";
    /// Reasoning output.
    pub const THINKING: &str = "thinking";
    /// Attachment chips.
    pub const ATTACHMENT: &str = "attachment";
    /// Status: idle.
    pub const STATUS_IDLE: &str = "status.idle";
    /// Status: streaming.
    pub const STATUS_STREAMING: &str = "status.streaming";
    /// Status: executing tools.
    pub const STATUS_TOOLS: &str = "status.tools";
    /// Status: error.
    pub const STATUS_ERROR: &str = "status.error";
    /// Fallback color for any tool the palette does not single out.
    pub const TOOL: &str = "tool";

    /// Role of a specific tool, for example `tool.read`.
    #[must_use]
    pub fn tool(name: &str) -> String {
        format!("{TOOL}.{name}")
    }
}

/// The 16 basic terminal colors, addressable by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedColor {
    /// Black.
    Black,
    /// Red.
    Red,
    /// Green.
    Green,
    /// Yellow.
    Yellow,
    /// Blue.
    Blue,
    /// Magenta.
    Magenta,
    /// Cyan.
    Cyan,
    /// Light gray.
    Gray,
    /// Dark gray.
    DarkGray,
    /// Bright red.
    LightRed,
    /// Bright green.
    LightGreen,
    /// Bright yellow.
    LightYellow,
    /// Bright blue.
    LightBlue,
    /// Bright magenta.
    LightMagenta,
    /// Bright cyan.
    LightCyan,
    /// White.
    White,
}

impl NamedColor {
    /// Parses a color name (also accepts `bright-*`, `light*` and `grey`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let name = value.trim().to_ascii_lowercase().replace([' ', '_'], "-");
        Some(match name.as_str() {
            "black" => Self::Black,
            "red" => Self::Red,
            "green" => Self::Green,
            "yellow" => Self::Yellow,
            "blue" => Self::Blue,
            "magenta" | "purple" => Self::Magenta,
            "cyan" | "teal" => Self::Cyan,
            "gray" | "grey" | "silver" => Self::Gray,
            "darkgray" | "dark-gray" | "dim" => Self::DarkGray,
            "lightred" | "light-red" | "bright-red" => Self::LightRed,
            "lightgreen" | "light-green" | "bright-green" => Self::LightGreen,
            "lightyellow" | "light-yellow" | "bright-yellow" => Self::LightYellow,
            "lightblue" | "light-blue" | "bright-blue" => Self::LightBlue,
            "lightmagenta" | "light-magenta" | "bright-magenta" => Self::LightMagenta,
            "lightcyan" | "light-cyan" | "bright-cyan" => Self::LightCyan,
            "white" => Self::White,
            _ => return None,
        })
    }

    /// Canonical name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Black => "black",
            Self::Red => "red",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Blue => "blue",
            Self::Magenta => "magenta",
            Self::Cyan => "cyan",
            Self::Gray => "gray",
            Self::DarkGray => "dark-gray",
            Self::LightRed => "light-red",
            Self::LightGreen => "light-green",
            Self::LightYellow => "light-yellow",
            Self::LightBlue => "light-blue",
            Self::LightMagenta => "light-magenta",
            Self::LightCyan => "light-cyan",
            Self::White => "white",
        }
    }

    /// The terminal color.
    #[must_use]
    pub fn to_ratatui(self) -> Color {
        match self {
            Self::Black => Color::Black,
            Self::Red => Color::Red,
            Self::Green => Color::Green,
            Self::Yellow => Color::Yellow,
            Self::Blue => Color::Blue,
            Self::Magenta => Color::Magenta,
            Self::Cyan => Color::Cyan,
            Self::Gray => Color::Gray,
            Self::DarkGray => Color::DarkGray,
            Self::LightRed => Color::LightRed,
            Self::LightGreen => Color::LightGreen,
            Self::LightYellow => Color::LightYellow,
            Self::LightBlue => Color::LightBlue,
            Self::LightMagenta => Color::LightMagenta,
            Self::LightCyan => Color::LightCyan,
            Self::White => Color::White,
        }
    }
}

/// One palette entry: true color, terminal index, or a named color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteColor {
    /// 24-bit color.
    Rgb(u8, u8, u8),
    /// Terminal palette index (0–255).
    Ansi(u8),
    /// One of the 16 basic colors.
    Named(NamedColor),
}

impl PaletteColor {
    /// Parses `#rrggbb`, `rrggbb`, `0`–`255`, or a color name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        let hex = value.strip_prefix('#').unwrap_or(value);
        if (hex.len() == 6 || hex.len() == 3) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            let expanded = if hex.len() == 3 {
                hex.chars().flat_map(|c| [c, c]).collect::<String>()
            } else {
                hex.to_string()
            };
            let red = u8::from_str_radix(&expanded[0..2], 16).ok()?;
            let green = u8::from_str_radix(&expanded[2..4], 16).ok()?;
            let blue = u8::from_str_radix(&expanded[4..6], 16).ok()?;
            return Some(Self::Rgb(red, green, blue));
        }
        if value.chars().all(|c| c.is_ascii_digit())
            && let Ok(index) = value.parse::<u8>()
        {
            return Some(Self::Ansi(index));
        }
        NamedColor::parse(value).map(Self::Named)
    }

    /// The terminal color.
    #[must_use]
    pub fn to_ratatui(self) -> Color {
        match self {
            Self::Rgb(red, green, blue) => Color::Rgb(red, green, blue),
            Self::Ansi(index) => Color::Indexed(index),
            Self::Named(named) => named.to_ratatui(),
        }
    }

    /// The canonical string form (round-trips through [`PaletteColor::parse`]).
    #[must_use]
    pub fn to_source(self) -> String {
        match self {
            Self::Rgb(red, green, blue) => format!("#{red:02x}{green:02x}{blue:02x}"),
            Self::Ansi(index) => index.to_string(),
            Self::Named(named) => named.as_str().to_string(),
        }
    }
}

impl fmt::Display for PaletteColor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_source())
    }
}

/// Which terminal background the palette is tuned for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Variant {
    /// Dark background.
    #[default]
    Dark,
    /// Light background.
    Light,
}

impl fmt::Display for Variant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dark => "dark",
            Self::Light => "light",
        })
    }
}

/// A palette: metadata plus open role→color entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorPalette {
    /// Stable identifier (`"own-harness-dark"`), used by theme settings later.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Terminal background this palette targets.
    pub variant: Variant,
    colors: BTreeMap<String, PaletteColor>,
}

impl Default for ColorPalette {
    fn default() -> Self {
        Self::default_dark()
    }
}

impl ColorPalette {
    /// The built-in dark palette.
    #[must_use]
    pub fn default_dark() -> Self {
        let mut palette = Self {
            id: "own-harness-dark".to_string(),
            name: "Own Harness Dark".to_string(),
            variant: Variant::Dark,
            colors: BTreeMap::new(),
        };
        for (role, color) in DEFAULT_DARK {
            if let Some(color) = PaletteColor::parse(color) {
                palette.set(role, color);
            }
        }
        palette
    }

    /// Reads `HARNESS_PALETTE` and `HARNESS_PALETTE_OVERRIDES`.
    ///
    /// Only the built-in palette exists so far, so a name other than `default`
    /// falls back to it with a warning. Overrides are the stopgap before theme
    /// files: `HARNESS_PALETTE_OVERRIDES="tool.read=#ff0000,primary=bright-blue"`.
    #[must_use]
    pub fn from_env() -> Self {
        let mut palette = Self::from_env_name();
        if let Ok(spec) = std::env::var(OVERRIDES_ENV) {
            let overrides = parse_override_spec(&spec);
            if !overrides.is_empty() {
                let errors = palette.apply_overrides(overrides);
                for error in errors {
                    tracing::warn!(%error, "ignoring palette override");
                }
            }
        }
        palette
    }

    fn from_env_name() -> Self {
        match std::env::var("HARNESS_PALETTE") {
            Ok(name) if !name.trim().is_empty() => {
                let name = name.trim();
                if name.eq_ignore_ascii_case("default")
                    || name.eq_ignore_ascii_case("own-harness-dark")
                    || name.eq_ignore_ascii_case("dark")
                {
                    Self::default_dark()
                } else {
                    tracing::warn!(
                        requested = name,
                        "no such palette; theme files are not loaded yet, using the built-in dark palette"
                    );
                    Self::default_dark()
                }
            }
            _ => Self::default_dark(),
        }
    }

    /// Builds an empty palette with metadata, for tests and future themes.
    #[must_use]
    pub fn empty(id: impl Into<String>, variant: Variant) -> Self {
        let id = id.into();
        Self {
            name: id.clone(),
            id,
            variant,
            colors: BTreeMap::new(),
        }
    }

    /// Resolves a role, walking the dotted fallback chain and ending at `text`.
    ///
    /// `tool.read` → `tool` → `text`, `status.error` → `status` → `text`.
    #[must_use]
    pub fn color(&self, role: &str) -> Color {
        self.spec(role)
            .map_or(Color::Reset, PaletteColor::to_ratatui)
    }

    /// Resolves a role to its entry, without converting.
    #[must_use]
    pub fn spec(&self, role: &str) -> Option<PaletteColor> {
        for candidate in role_chain(role) {
            if let Some(color) = self.colors.get(candidate) {
                return Some(*color);
            }
        }
        None
    }

    /// The color of one tool, using `tool.<name>` then `tool` then `text`.
    #[must_use]
    pub fn tool_color(&self, tool: &str) -> Color {
        self.color(&role::tool(tool))
    }

    /// Sets one role.
    pub fn set(&mut self, role: impl Into<String>, color: PaletteColor) {
        self.colors.insert(role.into(), color);
    }

    /// Applies role→color strings, returning the ones that were not colors.
    ///
    /// This is the seam for themes: unknown roles are accepted (roles are open),
    /// and the valid overrides stay applied even when some are rejected.
    pub fn apply_overrides<I, K, V>(&mut self, overrides: I) -> Vec<String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut errors = Vec::new();
        for (role, value) in overrides {
            let (role, value) = (role.into(), value.into());
            match PaletteColor::parse(&value) {
                Some(color) => self.set(role, color),
                None => errors.push(format!("{role}: `{value}` is not a color")),
            }
        }
        errors
    }

    /// Applies overrides and returns the palette, or the errors.
    pub fn with_overrides<I, K, V>(mut self, overrides: I) -> Result<Self, Vec<String>>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let errors = self.apply_overrides(overrides);
        if errors.is_empty() {
            Ok(self)
        } else {
            Err(errors)
        }
    }

    /// Every role the palette defines, sorted.
    #[must_use]
    pub fn roles(&self) -> Vec<&str> {
        self.colors.keys().map(String::as_str).collect()
    }

    /// Number of defined roles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.colors.len()
    }

    /// True when the palette defines no role at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.colors.is_empty()
    }
}

/// Environment variable holding `role=color` pairs separated by commas.
pub const OVERRIDES_ENV: &str = "HARNESS_PALETTE_OVERRIDES";

/// Parses `role=color,role=color` into pairs, ignoring empty entries.
#[must_use]
pub fn parse_override_spec(spec: &str) -> Vec<(String, String)> {
    spec.split(',')
        .filter_map(|entry| {
            let (role, value) = entry.split_once('=')?;
            let (role, value) = (role.trim(), value.trim());
            if role.is_empty() || value.is_empty() {
                return None;
            }
            Some((role.to_string(), value.to_string()))
        })
        .collect()
}

/// The fallback chain of a role: `a.b.c` → `a.b` → `a` → `text`.
fn role_chain(role: &str) -> Vec<&str> {
    let mut chain = Vec::new();
    let mut current = role;
    loop {
        chain.push(current);
        match current.rfind('.') {
            Some(index) => {
                current = &current[..index];
            }
            None => break,
        }
    }
    if !chain.contains(&role::TEXT) {
        chain.push(role::TEXT);
    }
    chain
}

/// The built-in dark palette, as role→color strings.
///
/// Colors are Catppuccin-flavoured: legible on a dark background without being
/// saturated, and distinguishable in a terminal that only renders 256 colors.
pub const DEFAULT_DARK: [(&str, &str); 35] = [
    // Base.
    (role::TEXT, "#cdd6f4"),
    (role::PRIMARY, "#89b4fa"),
    (role::SECONDARY, "#cba6f7"),
    (role::ACCENT, "#f9e2af"),
    (role::MUTED, "#7f849c"),
    (role::BORDER, "#45475a"),
    (role::PANEL, "#1e2030"),
    // Feedback.
    (role::SUCCESS, "#a6e3a1"),
    (role::WARN, "#f9e2af"),
    (role::INFO, "#89dceb"),
    (role::ERROR, "#f38ba8"),
    (role::CRITICAL, "#e64553"),
    // Conversation.
    (role::USER, "#89b4fa"),
    (role::AGENT, "#a6e3a1"),
    (role::THINKING, "#7f849c"),
    (role::ATTACHMENT, "#94e2d5"),
    // Status.
    (role::STATUS_IDLE, "#7f849c"),
    (role::STATUS_STREAMING, "#f9e2af"),
    (role::STATUS_TOOLS, "#89dceb"),
    (role::STATUS_ERROR, "#f38ba8"),
    // Tools.
    (role::TOOL, "#fab387"),
    ("tool.read", "#89dceb"),
    ("tool.write", "#f9e2af"),
    ("tool.edit", "#fab387"),
    ("tool.bash", "#a6e3a1"),
    ("tool.grep", "#cba6f7"),
    ("tool.glob", "#b4befe"),
    ("tool.list", "#b4befe"),
    ("tool.fetch", "#89b4fa"),
    ("tool.web", "#89b4fa"),
    ("tool.task", "#f5c2e7"),
    ("tool.todo", "#f9e2af"),
    ("tool.diff", "#94e2d5"),
    ("tool.think", "#7f849c"),
    ("tool.attach", "#94e2d5"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_named_and_indexed_colors() {
        assert_eq!(
            PaletteColor::parse("#89b4fa"),
            Some(PaletteColor::Rgb(0x89, 0xb4, 0xfa))
        );
        assert_eq!(
            PaletteColor::parse("89b4fa"),
            Some(PaletteColor::Rgb(0x89, 0xb4, 0xfa))
        );
        assert_eq!(
            PaletteColor::parse("#abc"),
            Some(PaletteColor::Rgb(0xaa, 0xbb, 0xcc))
        );
        assert_eq!(PaletteColor::parse("12"), Some(PaletteColor::Ansi(12)));
        assert_eq!(
            PaletteColor::parse("bright-red"),
            Some(PaletteColor::Named(NamedColor::LightRed))
        );
        assert_eq!(
            PaletteColor::parse("Dark Gray"),
            Some(PaletteColor::Named(NamedColor::DarkGray))
        );
        assert_eq!(PaletteColor::parse("nope"), None);
        assert_eq!(PaletteColor::parse("#12345"), None);
        assert_eq!(PaletteColor::parse(""), None);
    }

    #[test]
    fn color_strings_round_trip() {
        for source in ["#89b4fa", "12", "bright-blue", "#000000"] {
            let parsed = PaletteColor::parse(source).expect(source);
            assert_eq!(PaletteColor::parse(&parsed.to_source()), Some(parsed));
        }
    }

    #[test]
    fn lookups_walk_the_dotted_fallback_chain() {
        let mut palette = ColorPalette::empty("test", Variant::Dark);
        palette.set(role::TEXT, PaletteColor::Named(NamedColor::White));
        palette.set(role::TOOL, PaletteColor::Named(NamedColor::Yellow));
        palette.set("tool.read", PaletteColor::Named(NamedColor::Cyan));
        palette.set("status", PaletteColor::Named(NamedColor::Red));

        assert_eq!(palette.color("tool.read"), Color::Cyan, "exact role wins");
        assert_eq!(
            palette.tool_color("bash"),
            Color::Yellow,
            "an undefined tool falls back to `tool`"
        );
        assert_eq!(
            palette.color("status.tools"),
            Color::Red,
            "an undefined status falls back to `status`"
        );
        assert_eq!(
            palette.color("something.invented"),
            Color::White,
            "anything unknown falls back to text"
        );
    }

    #[test]
    fn overrides_accept_new_roles_and_report_bad_colors() {
        let palette = ColorPalette::default_dark()
            .with_overrides([
                ("tool.webfetch", "#ff00ff"),
                ("diff.added", "#00ff00"),
                (role::PRIMARY, "bright-blue"),
            ])
            .expect("all overrides are valid");
        assert_eq!(palette.color("tool.webfetch"), Color::Rgb(0xff, 0x00, 0xff));
        assert_eq!(palette.color("diff.added"), Color::Rgb(0x00, 0xff, 0x00));
        assert_eq!(palette.color(role::PRIMARY), Color::LightBlue);

        let errors = ColorPalette::default_dark()
            .with_overrides([(role::TEXT, "not-a-color")])
            .expect_err("invalid color");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("not-a-color"));
    }

    #[test]
    fn the_default_palette_defines_every_role_the_interface_asks_for() {
        let palette = ColorPalette::default_dark();
        assert_eq!(palette.variant, Variant::Dark);
        assert_eq!(palette.id, "own-harness-dark");
        for required in [
            role::TEXT,
            role::PRIMARY,
            role::SECONDARY,
            role::ACCENT,
            role::MUTED,
            role::BORDER,
            role::PANEL,
            role::SUCCESS,
            role::WARN,
            role::INFO,
            role::ERROR,
            role::CRITICAL,
            role::USER,
            role::AGENT,
            role::THINKING,
            role::ATTACHMENT,
            role::STATUS_IDLE,
            role::STATUS_STREAMING,
            role::STATUS_TOOLS,
            role::STATUS_ERROR,
            role::TOOL,
        ] {
            assert!(
                palette.spec(required).is_some(),
                "missing role `{required}`"
            );
        }
        assert_eq!(palette.len(), DEFAULT_DARK.len());
        assert!(palette.roles().contains(&"tool.bash"));
        assert!(palette.roles().contains(&"tool.edit"));
    }

    #[test]
    fn tool_names_map_to_their_own_roles() {
        let palette = ColorPalette::default_dark();
        assert_ne!(
            palette.tool_color("read"),
            palette.tool_color("bash"),
            "distinct tools get distinct colors"
        );
        assert_eq!(
            palette.tool_color("unknown-tool"),
            palette.color(role::TOOL)
        );
    }

    #[test]
    fn override_specs_parse_role_color_pairs() {
        let pairs = parse_override_spec("tool.read=#ff0000, primary = bright-blue ,,");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], ("tool.read".to_string(), "#ff0000".to_string()));
        assert_eq!(pairs[1], ("primary".to_string(), "bright-blue".to_string()));

        let mut palette = ColorPalette::default_dark();
        let errors = palette.apply_overrides(pairs);
        assert!(errors.is_empty());
        assert_eq!(palette.color("tool.read"), Color::Rgb(0xff, 0x00, 0x00));
        assert_eq!(palette.color(role::PRIMARY), Color::LightBlue);
    }

    #[test]
    fn a_bad_override_does_not_discard_the_good_ones() {
        let mut palette = ColorPalette::default_dark();
        let errors = palette.apply_overrides([("tool.read", "#123456"), ("text", "nope")]);
        assert_eq!(errors.len(), 1);
        assert_eq!(palette.color("tool.read"), Color::Rgb(0x12, 0x34, 0x56));
        assert_eq!(palette.color(role::TEXT), Color::Rgb(0xcd, 0xd6, 0xf4));
    }

    #[test]
    fn a_role_can_be_set_after_construction() {
        let mut palette = ColorPalette::default_dark();
        palette.set(role::ERROR, PaletteColor::Ansi(9));
        assert_eq!(palette.color(role::ERROR), Color::Indexed(9));
    }
}
