//! Presentation designs.
//!
//! The TUI is design-agnostic: it owns state, palette and input, and asks a
//! [`Design`] to turn one block of conversation into terminal lines. The default,
//! [`cards`], frames every block the model is sent again and paints a filled band
//! behind every block it never sees; [`claude`] is the marker-line reading.
//! Nothing in the interface knows which one it got.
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
    /// Palette role painted behind every cell of the block, or `None` for the
    /// terminal's own background.
    ///
    /// This is the shape the model relationship asks for: a block the model sees
    /// again is a card, a block it never sees is a band.
    pub background: Option<String>,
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

    /// Paints the block's cells with a palette role (a band).
    #[must_use]
    pub fn filled(mut self, role: impl Into<String>) -> Self {
        self.background = Some(role.into());
        self
    }

    /// True when this block is drawn as a frame.
    #[must_use]
    pub fn is_framed(&self) -> bool {
        self.border != Border::None
    }

    /// True when this block is painted with a background.
    #[must_use]
    pub fn is_filled(&self) -> bool {
        self.background.is_some()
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
    /// Palette role painted behind the block (from its [`BlockStyle`]).
    pub background: Option<&'a str>,
    /// Title the interface chose for the card's top border, overriding the
    /// style's static caption (a tool call is titled with its tool's name).
    pub title: Option<&'a str>,
    /// The header region: what was asked for (a tool call's input — the command
    /// the agent wrote). Drawn above a dividing rule.
    pub header: Option<&'a str>,
    /// The footer region: details under the body (duration, status, exit code),
    /// below a dividing rule.
    pub footer: Option<&'a str>,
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
///
/// A block whose style carries a background becomes a band: every row is padded
/// to the full width and painted, so the fill reads as one surface instead of
/// ragged text. A footer keeps its detail visible as one dim line under the body,
/// because that information is not decoration.
pub fn render_marker(view: &BlockView<'_>, lines: &mut Vec<Line<'static>>) {
    let indent = view.indent;
    let width = view.width.saturating_sub(indent + 2);
    let lead = Span::raw(" ".repeat(indent));
    let marker = if view.marker.is_empty() {
        Span::raw("  ")
    } else {
        Span::styled(
            format!("{} ", view.marker),
            view.style.add_modifier(Modifier::BOLD),
        )
    };

    // The first row carries the glyph — the header when there is one, else the
    // body; everything after it aligns under the body.
    let mut rows: Vec<(String, bool)> = Vec::new();
    for chunk in view.header.into_iter().flat_map(|head| wrap(head, width)) {
        rows.push((chunk, true));
    }
    if !view.text.trim().is_empty() {
        for chunk in wrap(view.text, width) {
            rows.push((chunk, false));
        }
    }
    for (index, (chunk, is_header)) in rows.into_iter().enumerate() {
        let prefix = if index == 0 {
            marker.clone()
        } else {
            Span::raw("  ")
        };
        let style = if is_header {
            view.style.add_modifier(Modifier::BOLD)
        } else {
            view.style
        };
        lines.push(paint(
            Line::from(vec![lead.clone(), prefix, Span::styled(chunk, style)]),
            view,
        ));
    }
    if let Some(footer) = view.footer {
        let dim = Style::default().fg(view.palette.color(palette::role::MUTED));
        for chunk in wrap(footer, width) {
            lines.push(paint(
                Line::from(vec![
                    Span::raw(" ".repeat(indent + 2)),
                    Span::styled(chunk, dim),
                ]),
                view,
            ));
        }
    }
}

/// Paints a row with the block's background and pads it to the block width.
///
/// No background means no padding: a marker line keeps its natural width so a
/// following block is not pushed around by invisible cells.
fn paint(mut line: Line<'static>, view: &BlockView<'_>) -> Line<'static> {
    let Some(role) = view.background else {
        return line;
    };
    let color = view.palette.color(role);
    let painted = line.to_string();
    let used = UnicodeWidthStr::width(painted.as_str());
    if used < view.width {
        line.spans.push(Span::styled(
            " ".repeat(view.width - used),
            Style::default().bg(color),
        ));
    }
    for span in &mut line.spans {
        span.style = span.style.bg(color);
    }
    line
}

/// Card layout:
///
/// ```text
/// ╭ <glyph> bash ──────────────────────────────╮
/// │ $ rg -n "own-harness" --glob '!target'     │   header: what was asked
/// ├────────────────────────────────────────────┤
/// │ 130                                        │   body: what came back
/// │ README.md:1:# own-harness                  │
/// ├────────────────────────────────────────────┤
/// │ ✔ done in 12 ms                            │   footer: how it went
/// ╰────────────────────────────────────────────╯
/// ```
///
/// The title sits in the top border (the interface's dynamic title wins over the
/// style's static caption), and the card is divided into up to three regions by
/// `├─┤` rules: the header (the input), the body (the output, a message, a diff)
/// and the footer (the details). A region that is absent simply leaves its rule
/// out, so a plain message stays one top rule, its text and one bottom rule.
/// The title carries the block's color, the walls use the palette's `border`
/// role.
pub fn render_card(view: &BlockView<'_>, caption: Option<&str>, lines: &mut Vec<Line<'static>>) {
    // "│ " + body + " │"
    let inner = view.width.saturating_sub(4);
    if inner == 0 {
        render_marker(view, lines);
        return;
    }

    let caption = view.title.or(caption);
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
    let has_body = !(body.len() == 1 && body[0].is_empty());
    if !has_body && view.header.is_none() && view.footer.is_none() {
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

    // A dividing rule between two regions: `├───┤`.
    let divider = || {
        Line::from(vec![Span::styled(
            format!("├{}┤", "─".repeat(view.width.saturating_sub(2))),
            wall,
        )])
    };
    let row = |chunk: &str, style: Style| {
        Line::from(vec![
            Span::styled("│ ", wall),
            Span::styled(pad_to(chunk, inner), style),
            Span::styled(" │", wall),
        ])
    };
    let header_style = view.style.add_modifier(Modifier::BOLD);
    if let Some(header) = view.header {
        for chunk in wrap(header, inner) {
            lines.push(paint(row(&chunk, header_style), view));
        }
        lines.push(divider());
    }
    if has_body {
        for chunk in body {
            lines.push(paint(row(&chunk, view.style), view));
        }
    }
    if let Some(footer) = view.footer {
        if has_body || view.header.is_some() {
            lines.push(divider());
        }
        let details = Style::default().fg(view.palette.color(palette::role::MUTED));
        for chunk in wrap(footer, inner) {
            lines.push(paint(row(&chunk, details), view));
        }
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

    /// Framed blocks for messages the model is sent, a filled band for the rows
    /// it never sees.
    ///
    /// The split follows the transcript itself: a user message, the answer, a
    /// tool call and its result are replayed to the model, so they are cards;
    /// reasoning (the providers drop it from the replayed assistant message), an
    /// attachment chip, a notice and a local failure are only ever shown here,
    /// so they are bands.
    #[must_use]
    pub fn cards() -> Self {
        let mut design = Self::new(
            "cards",
            "Cards",
            "a card for what the model sees, a band for what it does not",
        );
        for name in BOOK_BLOCKS {
            design.blocks.insert(name.to_string(), BlockStyle::marker());
        }
        // Sent to the model, and replayed to it on the next turn.
        for name in [block::USER, block::AGENT] {
            design.blocks.insert(
                name.to_string(),
                BlockStyle::card(name).body(crate::palette::role::TEXT),
            );
        }
        // A tool call and its result keep the interface's own colors: the tool's
        // `<name>` color, muted output, or `error` when the call failed. A failed
        // tool result is still a message the model reads, so it stays a card.
        for name in [block::TOOL, block::RESULT] {
            design
                .blocks
                .insert(name.to_string(), BlockStyle::card(name));
        }
        // Local only: never part of a request.
        for (name, role) in [
            (block::THINKING, crate::palette::role::MUTED),
            (block::ERROR, crate::palette::role::ERROR),
        ] {
            design.blocks.insert(
                name.to_string(),
                BlockStyle::marker()
                    .body(role)
                    .filled(crate::palette::role::PANEL),
            );
        }
        for name in [block::ATTACHMENT, block::NOTE] {
            design.blocks.insert(
                name.to_string(),
                BlockStyle::marker().filled(crate::palette::role::PANEL),
            );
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
    &["cards", "claude"]
}

/// The default design: a card for what the model is sent, a band for what it is
/// not.
#[must_use]
pub fn cards() -> Arc<dyn Design> {
    Arc::new(SpecDesign::cards())
}

/// Marker lines: the Claude-Code reading, one glyph per block.
#[must_use]
pub fn claude() -> Arc<dyn Design> {
    Arc::new(SpecDesign::claude())
}

/// Resolves a design by name (case-insensitive), with a couple of aliases.
#[must_use]
pub fn from_name(name: &str) -> Option<Arc<dyn Design>> {
    match name.trim().to_ascii_lowercase().as_str() {
        "cards" | "default" | "framed" | "boxes" => Some(cards()),
        "claude" | "markers" => Some(claude()),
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
                "unknown design; using cards"
            );
            cards()
        }),
        _ => cards(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_claude_design_is_marker_lines() {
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
    fn the_cards_design_frames_what_the_model_sees_and_fills_the_rest() {
        let design = cards();
        for name in [block::USER, block::AGENT, block::TOOL, block::RESULT] {
            let style = design.style(name).expect("a style");
            assert_eq!(style.border, Border::Rounded, "{name} is framed");
            assert_eq!(style.caption.as_deref(), Some(name), "{name} is captioned");
            assert!(!style.is_filled(), "{name} is not a band");
        }
        for name in [
            block::THINKING,
            block::ERROR,
            block::ATTACHMENT,
            block::NOTE,
        ] {
            let style = design.style(name).expect("a style");
            assert_eq!(style.border, Border::None, "{name} has no frame");
            assert!(style.is_filled(), "{name} is a band");
            assert_eq!(
                style.background.as_deref(),
                Some(crate::palette::role::PANEL)
            );
        }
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
            background: None,
            title: None,
            header: None,
            footer: None,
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
        assert_eq!(names(), &["cards", "claude"]);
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
    fn a_band_pads_to_the_block_width_and_paints_every_cell() {
        let palette = ColorPalette::default_dark();
        let fill = palette.color(crate::palette::role::PANEL);
        let view = BlockView {
            kind: block::THINKING,
            text: "short",
            marker: "~",
            style: Style::default(),
            width: 40,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
            background: Some(crate::palette::role::PANEL),
            title: None,
            header: None,
            footer: None,
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        assert_eq!(lines.len(), 1, "one row of reasoning");
        let row = &lines[0];
        assert_eq!(
            UnicodeWidthStr::width(row.to_string().as_str()),
            40,
            "the band is padded to the block width: {row:?}"
        );
        assert!(
            row.spans.iter().all(|span| span.style.bg == Some(fill)),
            "every cell carries the fill: {row:?}"
        );
        assert!(row.to_string().starts_with("~ short"), "{}", row);
    }

    #[test]
    fn a_marker_line_without_a_fill_keeps_its_natural_width() {
        let palette = ColorPalette::default_dark();
        let view = BlockView {
            kind: block::USER,
            text: "hi",
            marker: ">",
            style: Style::default(),
            width: 40,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
            background: None,
            title: None,
            header: None,
            footer: None,
        };
        let mut lines = Vec::new();
        render_marker(&view, &mut lines);
        assert_eq!(lines[0].to_string(), "> hi", "no invisible padding");
    }

    #[test]
    fn the_claude_design_paints_no_background() {
        let design = claude();
        for name in BOOK_BLOCKS {
            let style = design.style(name).expect("a style");
            assert!(!style.is_filled(), "{name} has no fill");
        }
    }

    #[test]
    fn a_header_overrides_the_static_caption() {
        let palette = ColorPalette::default_dark();
        let view = BlockView {
            kind: block::TOOL,
            text: "{\"command\":\"ls\"}",
            marker: "+",
            style: Style::default(),
            width: 40,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
            background: None,
            title: Some("bash"),
            header: None,
            footer: None,
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        let top = lines[0].to_string();
        assert!(top.contains(" bash "), "the title names the tool: {top}");
        assert!(
            !top.contains(" tool "),
            "the static caption is replaced: {top}"
        );
    }

    #[test]
    fn a_footer_sits_inside_the_frame_above_the_bottom_border() {
        let palette = ColorPalette::default_dark();
        let view = BlockView {
            kind: block::RESULT,
            text: "file-a\nfile-b",
            marker: "|",
            style: Style::default(),
            width: 40,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
            background: None,
            title: Some("bash"),
            header: Some("$ ls"),
            footer: Some("v done in 4 ms"),
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        let rendered = lines.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert!(rendered[0].starts_with('╭'), "{rendered:?}");
        assert!(
            rendered[rendered.len() - 1].starts_with('╰'),
            "{rendered:?}"
        );
        let footer = rendered
            .iter()
            .position(|line| line.contains("done in 4 ms"))
            .expect("the footer row");
        assert_eq!(
            footer,
            rendered.len() - 2,
            "the footer is the last row inside the frame: {rendered:?}"
        );
        let dividers = rendered.iter().filter(|row| row.starts_with('├')).count();
        assert_eq!(
            dividers, 2,
            "the card is divided into header, body and footer: {rendered:?}"
        );
        assert!(
            rendered[1].contains("$ ls"),
            "the input is the header region: {rendered:?}"
        );
        for row in &rendered {
            assert_eq!(
                UnicodeWidthStr::width(row.as_str()),
                40,
                "every row keeps the card width: {row:?}"
            );
        }
    }

    #[test]
    fn a_marker_line_shows_its_footer_as_one_dim_row() {
        let palette = ColorPalette::default_dark();
        let muted = palette.color(crate::palette::role::MUTED);
        let view = BlockView {
            kind: block::RESULT,
            text: "out",
            marker: "|",
            style: Style::default(),
            width: 40,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
            background: None,
            title: Some("bash"),
            header: Some("$ ls"),
            footer: Some("v done in 4 ms"),
        };
        let mut lines = Vec::new();
        render_marker(&view, &mut lines);
        assert_eq!(lines.len(), 3, "header, body and one detail row");
        let footer = lines[2].to_string();
        assert!(footer.contains("done in 4 ms"), "{footer}");
        assert!(
            lines[2]
                .spans
                .iter()
                .any(|span| span.style.fg == Some(muted)),
            "the details are dimmed"
        );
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
            background: None,
            title: None,
            header: None,
            footer: None,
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
            background: None,
            title: None,
            header: None,
            footer: None,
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
        // " ~ agent " is nine columns; a frame needs two corners, the caption and
        // at least two dashes.
        for width in [8, 9, 10, 11, 12] {
            let view = BlockView {
                kind: block::AGENT,
                text: "x",
                marker: "~",
                style: Style::default(),
                width,
                palette: &palette,
                icons: IconPack::Ascii,
                indent: 0,
                background: None,
                title: None,
                header: None,
                footer: None,
            };
            let mut lines = Vec::new();
            cards().render(&view, &mut lines);
            assert!(
                !lines.iter().any(|line| line.to_string().contains('╭')),
                "width {width} is too narrow for a caption, so no frame is drawn"
            );
        }

        // Corners, two dashes and the caption: the frame fits exactly.
        let view = BlockView {
            kind: block::AGENT,
            text: "x",
            marker: "~",
            style: Style::default(),
            width: 13,
            palette: &palette,
            icons: IconPack::Ascii,
            indent: 0,
            background: None,
            title: None,
            header: None,
            footer: None,
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        assert!(lines[0].to_string().contains('╭'));
        assert_eq!(UnicodeWidthStr::width(lines[0].to_string().as_str()), 13);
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
            background: None,
            title: None,
            header: None,
            footer: None,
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
            background: None,
            title: None,
            header: None,
            footer: None,
        };
        let mut lines = Vec::new();
        cards().render(&view, &mut lines);
        assert!(
            !lines.iter().any(|line| line.to_string().contains('╭')),
            "no frame below the minimum width"
        );
    }
}
