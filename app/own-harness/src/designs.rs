//! Designs the composition layer adds to the frontend's built-ins.
//!
//! `agent-tui` ships `claude` and `cards`; this crate shows how a design with its
//! own components looks, and how little it takes to add one: implement the trait,
//! override the hooks you care about, and register it in `main.rs`.

use std::sync::Arc;

use agent_tui::design::{
    BlockStyle, Border, CompletionView, Design, Field, InputView, Popup, SpecDesign, Surfaces,
    block,
};
use agent_tui::icons::Icon;
use agent_tui::layout::columns;
use agent_tui::palette::{self, ColorPalette};
use agent_tui::ratatui::style::{Modifier, Style};
use agent_tui::ratatui::text::{Line, Span};

/// A dense design: one-line blocks, a bare prompt, a one-row menu.
///
/// It keeps the block rendering of the built-in spec design (so messages look
/// familiar) and replaces the two components that carry most of the interface:
/// the prompt line and the completion popup.
#[derive(Debug)]
pub struct Compact {
    base: SpecDesign,
}

impl Compact {
    /// Builds the design.
    #[must_use]
    pub fn new() -> Self {
        let mut base = SpecDesign::new(
            "compact",
            "Compact",
            "bare prompt, one-row menu, tight blocks",
        );
        for kind in [
            block::USER,
            block::AGENT,
            block::THINKING,
            block::TOOL,
            block::RESULT,
            block::ERROR,
        ] {
            base.set(kind, BlockStyle::marker());
        }
        Self { base }
    }

    /// The design as the trait object the frontend takes.
    #[must_use]
    pub fn shared() -> Arc<dyn Design> {
        Arc::new(Self::new())
    }

    fn body(palette: &ColorPalette, role: &str) -> Style {
        Style::default().fg(palette.color(role))
    }
}

impl Default for Compact {
    fn default() -> Self {
        Self::new()
    }
}

impl Design for Compact {
    fn id(&self) -> &str {
        self.base.id()
    }

    fn name(&self) -> &str {
        self.base.name()
    }

    fn description(&self) -> &str {
        self.base.description()
    }

    fn blocks(&self) -> Vec<&str> {
        self.base.blocks()
    }

    fn style(&self, kind: &str) -> Option<&BlockStyle> {
        self.base.style(kind)
    }

    fn surfaces(&self) -> Surfaces {
        Surfaces {
            input: Border::None,
            completion: Border::None,
        }
    }

    /// `> text`, no frame, no second row: the caret follows the cursor column.
    fn input(&self, view: &InputView<'_>) -> Option<Field> {
        let marker = if view.running {
            view.ctx.icons.of(Icon::Thinking)
        } else {
            ">"
        };
        let prefix = format!("{marker} ");
        let head = view.text.chars().take(view.cursor).collect::<String>();
        let column = columns(&prefix) + columns(&head);
        let line = Line::from(vec![
            Span::styled(
                prefix,
                Self::body(view.ctx.palette, palette::role::PRIMARY).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                view.text.to_string(),
                Self::body(view.ctx.palette, palette::role::TEXT),
            ),
        ]);
        Some(Field {
            lines: vec![line],
            cursor: Some((u16::try_from(column).unwrap_or(u16::MAX), 0)),
        })
    }

    /// One row: the highlighted candidate and its hint, nothing else.
    fn completion(&self, view: &CompletionView<'_>) -> Option<Popup> {
        let row = view
            .rows
            .iter()
            .find(|row| row.selected)
            .or_else(|| view.rows.first())?;
        let mut spans = vec![
            Span::styled(
                "› ",
                Self::body(view.ctx.palette, palette::role::PRIMARY).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                row.value.to_string(),
                Self::body(view.ctx.palette, palette::role::TEXT),
            ),
        ];
        if let Some(hint) = row.hint {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(
                hint.to_string(),
                Self::body(view.ctx.palette, palette::role::MUTED),
            ));
        }
        if view.rows.len() > 1 {
            spans.push(Span::styled(
                format!("  +{} more", view.rows.len() - 1 + view.hidden),
                Self::body(view.ctx.palette, palette::role::MUTED),
            ));
        }
        Some(Popup {
            width: u16::try_from(view.ctx.width).unwrap_or(u16::MAX),
            lines: vec![Line::from(spans)],
        })
    }
}

/// The designs this crate adds, by name.
#[must_use]
pub fn from_name(name: &str) -> Option<Arc<dyn Design>> {
    match name {
        "compact" => Some(Compact::shared()),
        _ => None,
    }
}

/// Names for error messages and `--help`.
#[must_use]
pub fn names() -> Vec<&'static str> {
    vec!["compact"]
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_tui::icons::IconPack;

    fn context(palette: &ColorPalette) -> agent_tui::design::DesignContext<'_> {
        agent_tui::design::DesignContext {
            width: 80,
            height: 1,
            palette,
            icons: IconPack::Ascii,
        }
    }

    #[test]
    fn the_prompt_is_one_bare_line_with_the_caret_after_the_text() {
        let design = Compact::new();
        let palette = ColorPalette::default_dark();
        let view = InputView {
            ctx: context(&palette),
            text: "hello",
            cursor: 3,
            running: false,
        };
        let field = design.input(&view).expect("a prompt line");
        assert_eq!(field.lines.len(), 1);
        let rendered = field.lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(rendered, "> hello");
        assert_eq!(field.cursor, Some((5, 0)), "the marker is two columns");
    }

    #[test]
    fn the_menu_is_one_row_and_counts_what_is_hidden() {
        let design = Compact::new();
        let palette = ColorPalette::default_dark();
        let view = CompletionView {
            ctx: context(&palette),
            label: "/command",
            rows: vec![
                agent_tui::design::CompletionRow {
                    value: "/reload",
                    hint: Some("lifecycle"),
                    selected: false,
                },
                agent_tui::design::CompletionRow {
                    value: "/tools",
                    hint: Some("tools"),
                    selected: true,
                },
            ],
            hidden: 3,
        };
        let popup = design.completion(&view).expect("a popup");
        assert_eq!(popup.lines.len(), 1, "one row, not a list");
        let rendered = popup.lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert!(rendered.contains("/tools"), "{rendered}");
        assert!(rendered.contains("+4 more"), "{rendered}");
        assert_eq!(popup.width, 80);
    }

    #[test]
    fn the_design_is_reachable_by_name() {
        assert!(from_name("compact").is_some());
        assert!(from_name("nope").is_none());
        assert_eq!(names(), vec!["compact"]);
    }
}
