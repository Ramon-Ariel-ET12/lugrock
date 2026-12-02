//! Presentation designs.
//!
//! The TUI is design-agnostic: it owns state, palette and input, and asks a
//! [`Design`] to turn one block of conversation into terminal lines. The default
//! is the Claude-Code style (marker lines); [`cards`] is a second design that
//! frames each block. Nothing in the interface knows which one it got.
//!
//! Two properties make this extensible without touching the renderer:
//!
//! * [`block`] names are open strings (`user`, `agent`, `thinking`, `tool`,
//!   `result`, `error`, …), so a new block kind needs no enum variant;
//! * a design can either provide per-block specs ([`SpecDesign`], data-driven:
//!   frame or marker plus a caption) or implement [`Design::render`] itself and
//!   lay a block out however it wants.
//!
//! `HARNESS_DESIGN` (or `--design`) selects the built-in design; a theme file
//! would build a [`SpecDesign`] and call [`SpecDesign::set`].

use std::collections::BTreeMap;
use std::sync::Arc;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use unicode_width::UnicodeWidthStr;

use crate::icons::IconPack;
use crate::layout::{pad_to, wrap};
use crate::palette::{self, ColorPalette};

/// Block names the interface renders.
pub mod block {
    /// A user message.
    pub const USER: &str = "user";
    /// Assistant answer text.
    pub const AGENT: &str = "agent";
    /// Reasoning text.
    pub const THINKING: &str = "thinking";
    /// A tool call.
    pub const TOOL: &str = "tool";
    /// A tool result.
    pub const RESULT: &str = "result";
    /// A failure.
    pub const ERROR: &str = "error";
    /// An attachment chip.
    pub const ATTACHMENT: &str = "attachment";
    /// A one-line notice.
    pub const NOTE: &str = "note";
}

/// Narrower than this, a frame cannot hold a caption and is not worth drawing.
pub const MIN_CARD_WIDTH: usize = 12;

/// Frame drawn around a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Border {
    /// No frame: one marker glyph and the body.
    #[default]
    None,
    /// Rounded frame with the caption embedded in the top border.
    Rounded,
}

/// How one block kind is drawn by a [`SpecDesign`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockStyle {
    /// Frame around the block.
    pub border: Border,
    /// Caption in the top border (only meaningful with a frame).
    pub caption: Option<String>,
    /// Columns the whole block is indented, for nested output (a tool result
    /// sits under the tool call that produced it).
    pub indent: usize,
    /// Palette role for the body; `None` keeps the color the interface chose
    /// (a tool call keeps its `tool.<name>` color, for example).
    pub body_role: Option<String>,
}

impl BlockStyle {
    /// A marker line: no frame, body color from the interface.
    #[must_use]
    pub fn marker() -> Self {
        Self::default()
    }

    /// A framed card with a caption.
    #[must_use]
    pub fn card(caption: impl Into<String>) -> Self {
        Self {
            border: Border::Rounded,
            caption: Some(caption.into()),
            ..Self::default()
        }
    }

    /// Paints the body with a palette role instead of the interface's color.
    #[must_use]
    pub fn body(mut self, role: impl Into<String>) -> Self {
        self.body_role = Some(role.into());
        self
    }

    /// Indents the block (marker and body) by `columns`.
    #[must_use]
    pub fn indented(mut self, columns: usize) -> Self {
        self.indent = columns;
        self
    }

    /// True when this block is drawn as a frame.
    #[must_use]
    pub fn is_framed(&self) -> bool {
        self.border != Border::None
    }
}

/// Chrome around the prompt line and the completion list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surfaces {
    /// Frame around the input line.
    pub input: Border,
    /// Frame around the completion list.
    pub completion: Border,
}

/// Everything a design needs to draw one block.
///
/// The interface has already resolved the glyph, the color and the text; the
/// design decides the shape.
#[derive(Debug, Clone, Copy)]
pub struct BlockView<'a> {
    /// Block kind, one of [`block`].
    pub kind: &'a str,
    /// Body text, unwrapped.
    pub text: &'a str,
    /// Glyph the interface chose for this block (may be empty).
    pub marker: &'a str,
    /// Style of the body: the block's palette role, bold handled by the design.
    pub style: Style,
    /// Available width in characters.
    pub width: usize,
    /// Palette, for the frame color.
    pub palette: &'a ColorPalette,
    /// Glyph pack, for designs that draw their own chrome.
    pub icons: IconPack,
    /// Columns the block is indented (from its [`BlockStyle`]).
    pub indent: usize,
}

/// How one kind of block becomes terminal lines.
pub trait Design: Send + Sync + std::fmt::Debug {
    /// Stable id (`claude`, `cards`).
    fn id(&self) -> &str;
    /// Display name.
    fn name(&self) -> &str;
    /// One-line description.
    fn description(&self) -> &str;
    /// Block names this design styles.
    fn blocks(&self) -> Vec<&str>;
    /// Style of one block kind, when the design styles it.
    fn style(&self, kind: &str) -> Option<&BlockStyle>;

    /// Chrome around the prompt line and the completion list.
    fn surfaces(&self) -> Surfaces;

    /// Renders one block into `lines`.
    ///
    /// The default honors the block specs: a framed card when the block asks for
    /// one and the width allows it, a marker line otherwise. A design with its
    /// own layout overrides this instead of using specs.
    fn render(&self, view: &BlockView<'_>, lines: &mut Vec<Line<'static>>) {
        match self.style(view.kind) {
            Some(spec) if spec.border == Border::Rounded && view.width >= MIN_CARD_WIDTH => {
                render_card(view, spec.caption.as_deref(), lines);
            }
            _ => render_marker(view, lines),
        }
    }

    /// Draws the prompt line itself, or `None` to use the built-in boxed or
    /// plain prompt.
    ///
    /// This is the component hook for the input: a design that wants a different
    /// prompt (a bar, a two-line editor, a bordered field of its own) returns the
    /// lines and the cursor column it wants.
    fn input(&self, _view: &InputView<'_>) -> Option<Field> {
        None
    }

    /// Draws the completion popup, or `None` to use the built-in list.
    ///
    /// The popup is the interface's only modal: commands, skill names and
    /// `@paths` all go through it, so one hook covers every menu.
    fn completion(&self, _view: &CompletionView<'_>) -> Option<Popup> {
        None
    }
}

/// Geometry and palette every component hook receives.
#[derive(Debug, Clone, Copy)]
pub struct DesignContext<'a> {
    /// Width available to the component, in terminal columns.
    pub width: usize,
    /// Height available to the component, in rows.
    pub height: usize,
    /// Palette to resolve roles through.
    pub palette: &'a ColorPalette,
    /// Glyph pack.
    pub icons: IconPack,
}

/// Everything a design needs to draw the prompt line.
#[derive(Debug, Clone, Copy)]
pub struct InputView<'a> {
    /// Geometry and palette.
    pub ctx: DesignContext<'a>,
    /// Text in the line, without the marker.
    pub text: &'a str,
    /// Cursor position, in characters from the start.
    pub cursor: usize,
    /// True while a run is active.
    pub running: bool,
}

/// What a design returns for the prompt line.
#[derive(Debug, Clone)]
pub struct Field {
    /// Rows to draw, top to bottom.
    pub lines: Vec<Line<'static>>,
    /// Cursor as `(column, row)` inside the lines, when the design wants one.
    pub cursor: Option<(u16, u16)>,
}

/// One row of the completion popup.
#[derive(Debug, Clone, Copy)]
pub struct CompletionRow<'a> {
    /// Text accepted when the row is chosen (`/skills`, `app/`, `/skill:pdf`).
    pub value: &'a str,
    /// Dimmed description shown beside it.
    pub hint: Option<&'a str>,
    /// Whether the row is highlighted.
    pub selected: bool,
}

/// Everything a design needs to draw the completion popup.
#[derive(Debug, Clone)]
pub struct CompletionView<'a> {
    /// Geometry and palette.
    pub ctx: DesignContext<'a>,
    /// Heading the interface chose (`/command`, `@path`).
    pub label: &'a str,
    /// Rows to show, already ordered and bounded.
    pub rows: Vec<CompletionRow<'a>>,
    /// Candidates that did not fit.
    pub hidden: usize,
}

/// What a design returns for the completion popup.
#[derive(Debug, Clone)]
pub struct Popup {
    /// Width in terminal columns; the interface clamps it to the screen.
    pub width: u16,
    /// Rows to draw.
    pub lines: Vec<Line<'static>>,
}

/// Marker layout: `<glyph> text`, continuation lines aligned under the body.
pub fn render_marker(view: &BlockView<'_>, lines: &mut Vec<Line<'static>>) {
    let indent = view.indent;
    let width = view.width.saturating_sub(indent + 2);
    let wrapped = wrap(view.text, width);
    for (index, chunk) in wrapped.into_iter().enumerate() {
        let prefix = if index == 0 {
            if view.marker.is_empty() {
                Span::raw("  ")
            } else {
                Span::styled(
                    format!("{} ", view.marker),
                    view.style.add_modifier(Modifier::BOLD),
                )
            }
        } else {
            Span::raw("  ")
        };
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(indent)),
            prefix,
            Span::styled(chunk, view.style),
        ]));
    }
}

/// Card layout:
///
/// ```text
/// ╭ <glyph> caption ───────────────────────────╮
/// │ wrapped body text                            │
/// ╰──────────────────────────────────────────────╯
/// ```
///
/// The caption carries the block's color, the walls use the palette's `border`
/// role. There is no fill: a card is outline and text only.
pub fn render_card(view: &BlockView<'_>, caption: Option<&str>, lines: &mut Vec<Line<'static>>) {
    // "│ " + body + " │"
    let inner = view.width.saturating_sub(4);
    if inner == 0 {
        render_marker(view, lines);
        return;
    }

    let title = match (view.marker.is_empty(), caption) {
        (true, None) => String::new(),
        (true, Some(caption)) => format!(" {caption} "),
        (false, None) => format!(" {} ", view.marker),
        (false, Some(caption)) => format!(" {} {caption} ", view.marker),
    };
    // Two corners plus at least two dashes: a caption must not eat the frame.
    let title_width = UnicodeWidthStr::width(title.as_str());
    if view.width < title_width + 4 {
        render_marker(view, lines);
        return;
    }

    let body = wrap(view.text, inner);
    if body.len() == 1 && body[0].is_empty() {
        return;
    }

    let wall = Style::default().fg(view.palette.color(palette::role::BORDER));
    let fill = view.width - 2 - title_width;
    let mut top = vec![Span::styled("╭", wall)];
    if !title.is_empty() {
        top.push(Span::styled(title, view.style.add_modifier(Modifier::BOLD)));
    }
    top.push(Span::styled(format!("{}╮", "─".repeat(fill)), wall));
    lines.push(Line::from(top));

    for chunk in body {
        lines.push(Line::from(vec![
            Span::styled("│ ", wall),
            Span::styled(pad_to(&chunk, inner), view.style),
            Span::styled(" │", wall),
        ]));
    }

    lines.push(Line::from(vec![Span::styled(
        format!("╰{}╯", "─".repeat(view.width.saturating_sub(2))),
        wall,
    )]));
}

/// A data-driven design: a map from block kind to [`BlockStyle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecDesign {
    id: String,
    name: String,
    description: String,
    blocks: BTreeMap<String, BlockStyle>,
    surfaces: Surfaces,
}

impl SpecDesign {
    /// An empty design; every block falls back to a marker line.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            blocks: BTreeMap::new(),
            surfaces: Surfaces {
                input: Border::Rounded,
                completion: Border::None,
            },
        }
    }

    /// Marker lines: one icon per block, neutral body text, results indented
    /// under the call that produced them — the Claude-Code reading.
    #[must_use]
    pub fn claude() -> Self {
        let mut design = Self::new(
            "claude",
            "Claude",
            "marker lines: an icon per block, neutral text, indented results",
        );
        for name in BOOK_BLOCKS {
            design.blocks.insert(name.to_string(), BlockStyle::marker());
        }
        for (name, role) in [
            (block::USER, crate::palette::role::TEXT),
            (block::AGENT, crate::palette::role::TEXT),
            (block::THINKING, crate::palette::role::MUTED),
            (block::RESULT, crate::palette::role::MUTED),
            (block::ERROR, crate::palette::role::ERROR),
            (block::ATTACHMENT, crate::palette::role::MUTED),
            (block::NOTE, crate::palette::role::INFO),
        ] {
            design
                .blocks
                .insert(name.to_string(), BlockStyle::marker().body(role));
        }
        // A result belongs to the call above it.
        if let Some(result) = design.blocks.get_mut(block::RESULT) {
            result.indent = 2;
        }
        design.surfaces = Surfaces {
            input: Border::Rounded,
            completion: Border::None,
        };
        design
    }

    /// Framed blocks with the block name in the top border.
    #[must_use]
    pub fn cards() -> Self {
        let mut design = Self::new(
            "cards",
            "Cards",
            "framed blocks: the block name sits in the top border",
        );
        for name in BOOK_BLOCKS {
            design.blocks.insert(name.to_string(), BlockStyle::marker());
        }
        for (name, caption) in [
            (block::USER, "user"),
            (block::AGENT, "agent"),
            (block::THINKING, "thinking"),
            (block::TOOL, "tool"),
            (block::RESULT, "result"),
            (block::ERROR, "error"),
        ] {
            design
                .blocks
                .insert(name.to_string(), BlockStyle::card(caption));
        }
        for (name, role) in [
            (block::USER, crate::palette::role::TEXT),
            (block::AGENT, crate::palette::role::TEXT),
            (block::THINKING, crate::palette::role::MUTED),
            (block::RESULT, crate::palette::role::MUTED),
            (block::ERROR, crate::palette::role::ERROR),
        ] {
            if let Some(style) = design.blocks.get_mut(name) {
                style.body_role = Some(role.to_string());
            }
        }
        design.surfaces = Surfaces {
            input: Border::Rounded,
            completion: Border::Rounded,
        };
        design
    }

    /// Replaces the style of one block kind (the seam for theme files).
    pub fn set(&mut self, kind: impl Into<String>, style: BlockStyle) {
        self.blocks.insert(kind.into(), style);
    }
}

impl Design for SpecDesign {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn blocks(&self) -> Vec<&str> {
        self.blocks.keys().map(String::as_str).collect()
    }

    fn style(&self, kind: &str) -> Option<&BlockStyle> {
        self.blocks.get(kind)
    }

    fn surfaces(&self) -> Surfaces {
        self.surfaces
    }
}

/// Blocks every built-in design styles.
const BOOK_BLOCKS: [&str; 8] = [
    block::USER,
    block::AGENT,
    block::THINKING,
    block::TOOL,
    block::RESULT,
    block::ERROR,
    block::ATTACHMENT,
    block::NOTE,
];

/// Environment variable that selects the design.
pub const DESIGN_ENV: &str = "HARNESS_DESIGN";

/// The built-in design names, in the order interfaces list them.
#[must_use]
pub fn names() -> &'static [&'static str] {
    &["claude", "cards"]
}

/// The default design: Claude-Code-style marker lines.
#[must_use]
pub fn claude() -> Arc<dyn Design> {
    Arc::new(SpecDesign::claude())
}

/// Framed cards.
#[must_use]
pub fn cards() -> Arc<dyn Design> {
    Arc::new(SpecDesign::cards())
}

/// Resolves a design by name (case-insensitive), with a couple of aliases.
#[must_use]
pub fn from_name(name: &str) -> Option<Arc<dyn Design>> {
    match name.trim().to_ascii_lowercase().as_str() {
        "claude" | "default" | "markers" => Some(claude()),
        "cards" | "card" | "framed" | "boxes" => Some(cards()),
        _ => None,
    }
}

/// Reads `HARNESS_DESIGN`, falling back to the default with a warning when the
/// name is unknown.
#[must_use]
pub fn from_env() -> Arc<dyn Design> {
    match std::env::var(DESIGN_ENV) {
        Ok(name) if !name.trim().is_empty() => from_name(&name).unwrap_or_else(|| {
            tracing::warn!(
                requested = name,
                available = ?names(),
                "unknown design; using claude"
            );
            claude()
        }),
        _ => claude(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_design_is_marker_lines() {
        let design = claude();
        assert_eq!(design.id(), "claude");
        let thinking = design.style(block::THINKING).expect("a style");
        assert_eq!(thinking.border, Border::None, "no frame");
        assert_eq!(
            thinking.body_role.as_deref(),
            Some(crate::palette::role::MUTED),
            "reasoning is dimmed"
        );
        assert_eq!(
            design
                .style(block::USER)
                .and_then(|style| style.body_role.as_deref()),
            Some(crate::palette::role::TEXT),
            "the prompt body is neutral, the icon carries the role"
        );
        let result = design.style(block::RESULT).expect("a style");
        assert_eq!(result.indent, 2, "results nest under the call");
        assert_eq!(
            design.surfaces().completion,
            Border::None,
            "the claude completion list is borderless"
        );
    }

    #[test]
    fn the_cards_design_frames_the_conversation_blocks() {
        let design = cards();
        for name in [
            block::USER,
            block::AGENT,
            block::THINKING,
            block::TOOL,
            block::RESULT,
            block::ERROR,
        ] {
            let style = design.style(name).expect("a style");
            assert_eq!(style.border, Border::Rounded, "{name} is framed");
            assert_eq!(style.caption.as_deref(), Some(name), "{name} is captioned");
        }
        assert!(
            !design.style(block::NOTE).is_some_and(BlockStyle::is_framed),
            "a one-line notice stays a line"
        );
        assert!(
            !design
                .style(block::ATTACHMENT)
                .is_some_and(BlockStyle::is_framed)
        );
    }

    #[test]
    fn an_unknown_block_falls_back_to_a_marker_line() {
        let design = cards();
        assert!(design.style("diff").is_none());
        let view = BlockView {
            kind: "diff",
            text: "x",
            marker: "~",
            style: Style::default(),
            width: 40,
            palette: &ColorPalette::default_dark(),
            icons: IconPack::Ascii,
            indent: 0,
        };
        let mut lines = Vec::new();
        design.render(&view, &mut lines);
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].to_string().contains('╭'));
    }

    #[test]
    fn a_block_can_be_restyled_like_a_theme_would() {
        let mut design = SpecDesign::claude();
        design.set("diff", BlockStyle::card("diff"));
        assert_eq!(
            design
                .style("diff")
                .and_then(|style| style.caption.as_deref()),
            Some("diff")
        );
        assert!(design.blocks().contains(&"diff"));
        assert!(design.style("diff").is_some_and(BlockStyle::is_framed));
    }

    #[test]
    fn names_and_aliases_resolve() {
        assert_eq!(
            from_name("cards").map(|d| d.id().to_string()),
            Some("cards".into())
        );
        assert_eq!(
            from_name("CARDS").map(|d| d.id().to_string()),
            Some("cards".into())
        );
        assert_eq!(
            from_name("boxes").map(|d| d.id().to_string()),
            Some("cards".into())
        );
        assert_eq!(
            from_name(" claude ").map(|d| d.id().to_string()),
            Some("claude".into())
        );
        assert_eq!(
            from_name("markers").map(|d| d.id().to_string()),
            Some("claude".into())
        );
        assert!(from_name("neon").is_none());
        assert_eq!(names(), &["claude", "cards"]);
    }

    #[test]
    fn every_design_styles_the_blocks_the_interface_asks_for() {
        for design in [claude(), cards()] {
            for name in BOOK_BLOCKS {
                assert!(
                    design.style(name).is_some(),
                    "{} misses {name}",
                    design.id()
                );
            }
        }
    }

    #[test]
    fn a_custom_design_owns_the_layout() {
        /// Ignores specs and renders every block as «text».
        #[derive(Debug)]
        struct Terse;
        impl Design for Terse {
            fn id(&self) -> &'static str {
                "terse"
            }
            fn name(&self) -> &'static str {
                "Terse"
            }
            fn description(&self) -> &'static str {
                "no chrome at all"
            }
            fn blocks(&self) -> Vec<&str> {
                Vec::new()
            }
            fn style(&self, _kind: &str) -> Option<&BlockStyle> {
                None
            }
            fn surfaces(&self) -> Surfaces {
                Surfaces {
                    input: Border::None,
                    completion: Border::None,
                }
            }
            fn render(&self, view: &BlockView<'_>, lines: &mut Vec<Line<'static>>) {
                lines.push(Line::from(format!("«{}»", view.text)));
            }
        }

        let view = BlockView {
            kind: block::AGENT,
            text: "hello",
            marker: ">",
            style: Style::default(),
            width: 80,
            palette: &ColorPalette::default_dark(),
            icons: IconPack::Ascii,
            indent: 0,
        };
        let mut lines = Vec::new();
        Terse.render(&view, &mut lines);
        assert_eq!(lines[0].to_string(), "«hello»");
    }

    #[test]
    fn a_card_top_border_is_exactly_the_requested_width() {
        let palette = ColorPalette::default_dark();
        let view = BlockView {
            kind: block::THINKING,
            text: "reasoning",
            marker: "~",
            style: Style::default(),
            width: 40,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
        };
        let mut lines = Vec::new();
        render_card(&view, Some("thinking"), &mut lines);
        assert_eq!(lines[0].to_string().chars().count(), 40);
        assert_eq!(
            lines.last().expect("bottom").to_string().chars().count(),
            40
        );
        for body in &lines[1..lines.len() - 1] {
            assert_eq!(body.to_string().chars().count(), 40);
        }
    }

    #[test]
    fn a_caption_that_does_not_fit_falls_back_to_markers() {
        let palette = ColorPalette::default_dark();
        for width in [12, 13, 14, 15] {
            let view = BlockView {
                kind: block::THINKING,
                text: "x",
                marker: "~",
                style: Style::default(),
                width,
                palette: &palette,
                icons: IconPack::Ascii,
                indent: 0,
            };
            let mut lines = Vec::new();
            cards().render(&view, &mut lines);
            assert!(
                !lines.iter().any(|line| line.to_string().contains('╭')),
                "width {width} is too narrow for a caption, so no frame is drawn"
            );
        }

        // One column more than corners+caption+dashes: the frame fits exactly.
        let view = BlockView {
            kind: block::THINKING,
            text: "x",
            marker: "",
            style: Style::default(),
            width: 16,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        assert!(lines[0].to_string().contains('╭'));
        assert_eq!(UnicodeWidthStr::width(lines[0].to_string().as_str()), 16);
    }

    #[test]
    fn wide_glyphs_keep_the_card_walls_aligned() {
        let palette = ColorPalette::default_dark();
        let view = BlockView {
            kind: block::AGENT,
            text: "日本語のテキストと 👋 emoji",
            marker: "",
            style: Style::default(),
            width: 24,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
        };
        let mut lines = Vec::new();
        render_card(&view, Some("agent"), &mut lines);
        for line in &lines {
            let text = line.to_string();
            assert_eq!(
                UnicodeWidthStr::width(text.as_str()),
                24,
                "every card row is exactly the card width: {text:?}"
            );
        }
    }

    #[test]
    fn a_narrow_terminal_falls_back_to_markers() {
        let palette = ColorPalette::default_dark();
        let view = BlockView {
            kind: block::AGENT,
            text: "hi",
            marker: ">",
            style: Style::default(),
            width: 6,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        assert!(
            !lines.iter().any(|line| line.to_string().contains('╭')),
            "no frame below the minimum width"
        );
    }
}
