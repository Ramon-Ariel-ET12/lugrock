//! Rendering: a Claude-Code-style transcript, a single prompt line, and a
//! metrics footer, drawn with the selected glyph pack and color palette.
//!
//! Every color comes from [`crate::palette`] by semantic role, never from a
//! literal: a theme can restyle the interface by defining roles, including
//! `tool.<name>` for individual tools.

use harness_sdk::{
    AgentStatus, AssistantMessage, Content, ContextUsage, CostClass, Message, ModelInfo, ToolCall,
    ToolResultMessage,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::app::AppState;
use crate::attach;
use crate::design::{self, BlockView, Border, Design};
use crate::format;
use crate::icons::{Icon, IconPack};
use crate::interaction;
use crate::layout::{FrameGlyphs, box_row, pad_to, rule, wrap};
use crate::palette::{self, ColorPalette};

/// Below this width the footer stacks its pairs instead of using two columns.
const WIDE_FOOTER: u16 = 96;
/// Height the completion list may grow to.
const COMPLETION_ROWS: usize = 18;

/// Widest the completion popup grows, so a very wide terminal still reads as a
/// list rather than one line stretched across the screen.
const POPUP_MAX_WIDTH: u16 = crate::layout::POPUP_MAX_WIDTH;

/// What a cell is, in palette terms.
type Role = &'static str;

/// Glyph and color context shared by every drawing helper.
struct Look<'a> {
    icons: IconPack,
    palette: &'a ColorPalette,
    design: &'a Arc<dyn Design>,
}

impl<'a> Look<'a> {
    fn new(app: &'a AppState) -> Self {
        Self {
            icons: app.icons,
            palette: &app.palette,
            design: &app.design,
        }
    }

    fn color(&self, role: Role) -> Color {
        self.palette.color(role)
    }

    fn style(&self, role: Role) -> Style {
        Style::default().fg(self.color(role))
    }
}

/// One footer row: either full width or a left/right pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FooterRow {
    /// A single line spanning the terminal.
    Full {
        /// Text.
        text: String,
        /// Palette role of the text.
        role: Role,
    },
    /// A pair, shown side by side on a wide terminal.
    Split {
        /// Left column text.
        left: String,
        /// Left column role.
        left_role: Role,
        /// Right column text.
        right: String,
        /// Right column role.
        right_role: Role,
        /// Right-align the right column (used for key hints).
        right_aligned: bool,
    },
}

/// Draws the whole interface.
pub fn draw(frame: &mut Frame<'_>, app: &mut AppState) {
    let area = frame.area();
    // Captions that must fit the window (the session name on the prompt's edge)
    // read the width from here rather than taking it as an argument.
    app.width = usize::from(area.width);
    // Rebuilding every line on every draw is the interface's dominant cost on a
    // long session: the loop draws on each streamed delta and five times a second
    // while idle. The cache is refreshed in one place, before anything borrows the
    // app immutably.
    let conversation_width = area.width.saturating_sub(1).max(10);
    app.refresh_transcript(usize::from(conversation_width));
    let look = Look::new(app);
    let rows = footer_rows(app);
    let footer_height = footer_height(&rows, area.width);
    let boxed_input = app.design.surfaces().input == Border::Rounded;

    let (chunks, input_area) = if boxed_input {
        let chunks = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(3),
            Constraint::Length(footer_height),
        ])
        .split(area);
        (chunks.to_vec(), chunks[1])
    } else {
        let chunks = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(footer_height),
        ])
        .split(area);
        (chunks.to_vec(), chunks[2])
    };

    // A picker takes the footer's place: it owns the bottom of the screen, where
    // the prompt line and the metrics were, and the transcript keeps the rows
    // above it. Nothing floats between the conversation and the input.
    if let Some(open) = app.interactions.open() {
        let popup = open.render(area, look.palette, look.icons);
        let rows = area.height.saturating_sub(popup.area.height);
        draw_conversation(
            frame,
            Rect {
                height: rows,
                ..area
            },
            app,
            &look,
        );
        draw_interaction(frame, &popup);
        return;
    }
    let conversation = chunks[0];
    draw_conversation(frame, conversation, app, &look);
    if !boxed_input {
        draw_prompt_rule(frame, chunks[1], app, &look);
        draw_rule(frame, chunks[3], &look);
    }
    draw_input(frame, input_area, app, &look);
    draw_footer(frame, chunks[chunks.len() - 1], &rows, &look);
    draw_completion(frame, input_area, app, &look);
}

/// Draws the open interaction request, if there is one.
fn draw_interaction(frame: &mut Frame<'_>, popup: &interaction::RenderedPopup) {
    if popup.area.width == 0 || popup.area.height == 0 {
        return;
    }
    // The block owns its rows: clearing them is what keeps the landing panel or a
    // stale transcript line from showing through on either side.
    frame.render_widget(Clear, popup.area);
    frame.render_widget(Paragraph::new(popup.lines.clone()), popup.area);
    if let Some((x, y)) = popup.cursor {
        frame.set_cursor_position((x, y));
    }
}

/// The status as it rides the prompt's own edge: icon, word, and the run's age.
fn status_caption(app: &AppState) -> (String, Role) {
    let status = app.snapshot.status;
    let role = match status {
        AgentStatus::Idle => palette::role::STATUS_IDLE,
        AgentStatus::Streaming => palette::role::STATUS_STREAMING,
        AgentStatus::ExecutingTools => palette::role::STATUS_TOOLS,
        AgentStatus::Error => palette::role::STATUS_ERROR,
    };
    let icon = match status {
        AgentStatus::Idle => Icon::StatusIdle,
        AgentStatus::Streaming => Icon::StatusStreaming,
        AgentStatus::ExecutingTools => Icon::StatusTools,
        AgentStatus::Error => Icon::StatusError,
    };
    (
        format!("{} {}", app.icons.of(icon), app.status_text()),
        role,
    )
}

/// The session's name, shown at the right end of the prompt's edge.
///
/// A name, never an id: `session-1a2b3c` is where the transcript is stored, not
/// something to look at. A session the model has not named yet shows its title
/// (the first thing said in it), and a session with neither shows nothing — the
/// edge is chrome, and an unnamed conversation does not need to announce itself.
///
/// The runtime is the only writer, so naming the session from either side (the
/// `session_name` tool, `/rename`) renames the edge without the interface
/// tracking which happened.
fn session_caption(app: &AppState) -> Option<String> {
    let name = app.session_name.as_deref()?.trim();
    if name.is_empty() {
        return None;
    }
    // The caption sits in the top border of the prompt box; a name wider than a
    // third of the window would push the status out of it.
    let budget = 48.min(app.width.max(24) / 3);
    Some(take_chars(name, budget))
}

/// `text` cut to `max` characters, with `…` when it was cut.
fn take_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// The line above the prompt, carrying the captions of the whole input block:
/// `╭─ ● Idle ─────────── session-a ─╮` when the prompt is boxed, `─ ● Idle ───
/// ──────── session-a ─` when it is a bare line between two rules. The right
/// caption goes first when the terminal is too narrow for both.
fn prompt_edge(width: u16, boxed: bool, app: &AppState, look: &Look<'_>) -> Line<'static> {
    let wall = look.style(palette::role::BORDER);
    let (left, left_role) = status_caption(app);
    let right = session_caption(app);
    // Open glyph, the bar after it and the closing glyph take one column each;
    // what is left is shared by the captions and the fill between them.
    let usable = usize::from(width).saturating_sub(3);
    let mut left_width = left.chars().count() + 2;
    let mut right = right.map(|text| format!(" {text} "));
    let mut right_width = right.as_ref().map_or(0, |text| text.chars().count());
    if left_width + right_width > usable {
        // The session name gives way to the status, not the other way around.
        right = None;
        right_width = 0;
    }
    if left_width > usable {
        let keep = usable.saturating_sub(2);
        let kept = left.chars().take(keep).collect::<String>();
        left_width = kept.chars().count() + 2;
        return edge_spans(
            wall,
            &format!(" {kept} "),
            look.style(left_role),
            "",
            None,
            usable.saturating_sub(left_width),
            boxed,
        );
    }
    let fill = usable.saturating_sub(left_width + right_width);
    edge_spans(
        wall,
        &format!(" {left} "),
        look.style(left_role),
        right.as_deref().unwrap_or(""),
        right.as_ref().map(|_| look.style(palette::role::MUTED)),
        fill,
        boxed,
    )
}

/// Assembles the edge: wall, caption, fill, caption, wall.
fn edge_spans(
    wall: Style,
    left: &str,
    left_style: Style,
    right: &str,
    right_style: Option<Style>,
    fill: usize,
    boxed: bool,
) -> Line<'static> {
    let glyphs = FrameGlyphs::ROUNDED;
    let (open, close) = if boxed {
        (glyphs.top_left, glyphs.top_right)
    } else {
        (glyphs.horizontal, glyphs.horizontal)
    };
    let mut spans = vec![
        Span::styled(open.to_string(), wall),
        Span::styled("─".to_string(), wall),
        Span::styled(left.to_string(), left_style),
        Span::styled(rule(fill, glyphs.horizontal), wall),
    ];
    if let Some(style) = right_style {
        spans.push(Span::styled(right.to_string(), style));
    }
    spans.push(Span::styled(close.to_string(), wall));
    Line::from(spans)
}

/// The rule above an unboxed prompt: a plain line, captioned when it can be.
fn draw_prompt_rule(frame: &mut Frame<'_>, area: Rect, app: &AppState, look: &Look<'_>) {
    frame.render_widget(
        Paragraph::new(prompt_edge(area.width, false, app, look)),
        area,
    );
}

fn draw_rule(frame: &mut Frame<'_>, area: Rect, look: &Look<'_>) {
    let rule = rule(usize::from(area.width), FrameGlyphs::ROUNDED.horizontal);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            rule,
            look.style(palette::role::BORDER),
        ))),
        area,
    );
}

fn draw_conversation(frame: &mut Frame<'_>, area: Rect, app: &AppState, look: &Look<'_>) {
    // The cache was filled by `AppState::refresh_transcript` before this draw,
    // using this same width, so no line is rebuilt unless an input changed.
    let mut lines = app.transcript.to_vec();
    let height = usize::from(area.height);

    let offset = if landing(app) {
        // Keep the banner pinned, and centre the panel in the rest of the area so
        // the empty state uses the screen instead of stacking everything on top.
        const BANNER: usize = 3;
        if lines.len() > BANNER && height > BANNER {
            let panel = lines.split_off(BANNER);
            let pad = (height - BANNER).saturating_sub(panel.len()) / 2;
            for _ in 0..pad {
                lines.push(Line::from(""));
            }
            lines.extend(panel);
        }
        if lines.len() > height {
            lines.truncate(height);
        }
        0
    } else {
        // `scroll_back` counts lines hidden at the bottom; the renderer clamps
        // it so scrolling past the first line stops at the first line.
        lines
            .len()
            .saturating_sub(height)
            .saturating_sub(app.scroll_back)
    };
    let _ = look;

    let paragraph = Paragraph::new(lines).scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

/// Geometry and palette handed to a design's component hooks.
fn design_context<'a>(area: Rect, look: &Look<'a>) -> design::DesignContext<'a> {
    design::DesignContext {
        width: usize::from(area.width),
        height: usize::from(area.height),
        palette: look.palette,
        icons: look.icons,
    }
}

fn draw_input(frame: &mut Frame<'_>, area: Rect, app: &AppState, look: &Look<'_>) {
    // A design may draw the prompt itself; the built-in boxed/plain prompt is the
    // fallback, so a design only implements what it wants to change.
    let text = app.input.text();
    let view = design::InputView {
        ctx: design_context(area, look),
        text: &text,
        cursor: app.input.cursor(),
        running: app.is_running(),
    };
    if let Some(field) = look.design.input(&view) {
        frame.render_widget(Paragraph::new(field.lines), area);
        if let Some((x, y)) = field.cursor {
            let x = area.x.saturating_add(x);
            let y = area.y.saturating_add(y);
            if x < area.x.saturating_add(area.width) && y < area.y.saturating_add(area.height) {
                frame.set_cursor_position((x, y));
            }
        }
        return;
    }
    let (marker, style) = if app.is_running() {
        (
            look.icons.of(Icon::Thinking),
            look.style(palette::role::ACCENT),
        )
    } else {
        ("❯", look.style(palette::role::PRIMARY))
    };
    let marker_columns: usize = 2;

    if look.design.surfaces().input == Border::Rounded && area.height >= 3 {
        let wall = look.style(palette::role::BORDER);
        let width = usize::from(area.width);
        // "│ " + body + " │"
        let inner = width.saturating_sub(4);
        let text_width = inner.saturating_sub(marker_columns);
        // Columns, not characters. The prompt box is three fixed rows, so the text
        // must fit in one line: `visible` returns a window that fits (scrolled so
        // the caret stays visible), and `pad_to` pads by display width rather than
        // by character count.
        let (visible, caret_column) = app.input.visible(text_width);
        let body = pad_to(&visible, text_width);
        debug_assert!(
            unicode_width::UnicodeWidthStr::width(body.as_str()) <= text_width,
            "the prompt body is {body:?} in {text_width} columns"
        );
        let muted = look.style(palette::role::TEXT);
        let lines = vec![
            prompt_edge(area.width, true, app, look),
            Line::from(vec![
                Span::styled("│ ", wall),
                Span::styled(format!("{marker} "), style.add_modifier(Modifier::BOLD)),
                Span::styled(body, muted),
                Span::styled(" │", wall),
            ]),
            Line::from(Span::styled(
                box_row(width, FrameGlyphs::ROUNDED, crate::layout::BoxEdge::Bottom),
                wall,
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        let x = area
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(marker_columns + caret_column).unwrap_or(u16::MAX));
        if x < area.x.saturating_add(area.width) {
            frame.set_cursor_position((x, area.y.saturating_add(1)));
        }
        return;
    }

    let line = Line::from(vec![
        Span::styled(format!("{marker} "), style.add_modifier(Modifier::BOLD)),
        Span::raw(app.input.text()),
    ]);
    frame.render_widget(Paragraph::new(line), area);

    let x = area
        .x
        .saturating_add(u16::try_from(marker_columns).unwrap_or(0))
        .saturating_add(u16::try_from(app.input.cursor_column()).unwrap_or(u16::MAX));
    if x < area.x.saturating_add(area.width) {
        frame.set_cursor_position((x, area.y));
    }
}

fn draw_completion(frame: &mut Frame<'_>, input: Rect, app: &AppState, look: &Look<'_>) {
    let Some(completion) = &app.completion else {
        return;
    };
    if completion.candidates.is_empty() {
        return;
    }
    let rows = completion.candidates.len().min(COMPLETION_ROWS);
    let framed = look.design.surfaces().completion == Border::Rounded;
    let label = match completion.kind {
        crate::app::CompletionKind::Command => "/command",
        crate::app::CompletionKind::Skill => "/skill",
        crate::app::CompletionKind::Path => "@path",
    };
    // A design may draw the popup itself. It gets the rows already ordered and
    // bounded, so it never has to re-implement matching or the selection.
    let view = design::CompletionView {
        ctx: design_context(input, look),
        label,
        rows: completion
            .candidates
            .iter()
            .take(rows)
            .enumerate()
            .map(|(index, candidate)| design::CompletionRow {
                value: candidate.value.as_str(),
                hint: candidate.hint.as_deref(),
                selected: index == completion.selected,
            })
            .collect(),
        hidden: completion.candidates.len().saturating_sub(rows),
    };
    if let Some(popup) = look.design.completion(&view) {
        let width = crate::layout::popup_size(
            ratatui::layout::Size {
                width: input.width,
                height: input.y,
            },
            ratatui::layout::Size {
                width: popup.width,
                height: u16::try_from(popup.lines.len()).unwrap_or(1),
            },
            POPUP_MAX_WIDTH,
        )
        .width;
        let height = u16::try_from(popup.lines.len())
            .unwrap_or(1)
            .min(input.y.max(1));
        let y = input.y.saturating_sub(height);
        let area = Rect::new(input.x, y, width, height);
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(popup.lines), area);
        return;
    }
    // Never taller than the space above the prompt: on a short terminal the list
    // shrinks instead of painting over the input and the footer.
    let height =
        (u16::try_from(rows).unwrap_or(8) + if framed { 2 } else { 1 }).min(input.y.max(1));
    // The list uses the width it is given: a narrow popup leaves most of the
    // screen empty and clips the descriptions that make it useful. One column of
    // margin keeps the popup off the terminal edge.
    let width = crate::layout::popup_size(
        ratatui::layout::Size {
            width: input.width.saturating_sub(2),
            height: input.y,
        },
        ratatui::layout::Size {
            width: POPUP_MAX_WIDTH,
            height: u16::try_from(rows.saturating_add(2)).unwrap_or(u16::MAX),
        },
        POPUP_MAX_WIDTH,
    )
    .width;
    let y = input.y.saturating_sub(height);
    let area = Rect::new(input.x, y, width, height);

    let popup_columns = usize::from(width);
    // Descriptions line up in one column, sized to the longest visible command.
    let value_column = completion
        .candidates
        .iter()
        .take(rows)
        .map(|candidate| candidate.value.chars().count())
        .max()
        .unwrap_or(0);
    let hint_start = 3 + value_column + 2;
    let items = completion
        .candidates
        .iter()
        .take(rows)
        .map(|candidate| {
            let is_command = candidate.value.starts_with('/');
            let is_dir = candidate.value.ends_with('/');
            let (glyph, role): (&str, Role) = if is_command {
                (look.icons.of(Icon::Command), palette::role::PRIMARY)
            } else if is_dir {
                (look.icons.of(Icon::Folder), palette::role::PRIMARY)
            } else {
                (look.icons.of(Icon::File), palette::role::MUTED)
            };
            let mut spans = vec![
                Span::styled(" ", look.style(palette::role::MUTED)),
                Span::styled(format!("{glyph} "), look.style(role)),
                Span::styled(candidate.value.clone(), look.style(palette::role::TEXT)),
            ];
            if let Some(hint) = &candidate.hint {
                // The description starts at a stable column so the list reads as
                // a table, and is clipped to the popup rather than overflowing.
                let label = 1 + 2 + candidate.value.chars().count();
                let column = hint_start.min(popup_columns.saturating_sub(4));
                let room = popup_columns.saturating_sub(column + 1);
                if room > 0 && column > label {
                    spans.push(Span::raw(" ".repeat(column - label)));
                    spans.push(Span::styled(
                        hint.chars().take(room).collect::<String>(),
                        look.style(palette::role::MUTED),
                    ));
                }
            }
            // Pad to the popup width so the selected row's background and the
            // list itself reach the right edge instead of stopping at the text.
            let used = spans
                .iter()
                .map(|span| crate::layout::columns(&span.content))
                .sum::<usize>();
            let inner = popup_columns.saturating_sub(if framed { 2 } else { 0 });
            if used < inner {
                spans.push(Span::raw(" ".repeat(inner - used)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect::<Vec<_>>();

    let hidden = completion.candidates.len().saturating_sub(rows);
    let label = match completion.kind {
        crate::app::CompletionKind::Command => "/command",
        crate::app::CompletionKind::Skill => "/skill",
        crate::app::CompletionKind::Path => "@path",
    };
    let title = if hidden > 0 {
        format!(" {label} · {hidden} more ")
    } else {
        format!(" {label} · {} · ⇥ complete ", completion.candidates.len())
    };
    let mut list = List::new(items).highlight_style(
        Style::default()
            .bg(look.color(palette::role::BORDER))
            .fg(look.color(palette::role::TEXT)),
    );
    let list_area = if framed {
        list = list.block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(look.style(palette::role::BORDER))
                .title(Span::styled(
                    title.clone(),
                    look.style(palette::role::MUTED),
                )),
        );
        area
    } else {
        Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width,
            area.height.saturating_sub(1),
        )
    };

    let mut state = ListState::default();
    state.select(Some(completion.selected.min(rows.saturating_sub(1))));
    frame.render_widget(Clear, area);
    if !framed {
        // A borderless list keeps its header on its own line, so the popup never
        // collides with the prompt box below it. The header is drawn after the
        // clear, or the clear would erase it.
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                title,
                look.style(palette::role::MUTED),
            ))),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    frame.render_stateful_widget(list, list_area, &mut state);
}

fn footer_height(rows: &[FooterRow], width: u16) -> u16 {
    let wide = width >= WIDE_FOOTER;
    let lines = rows
        .iter()
        .map(|row| match row {
            FooterRow::Full { .. } => 1,
            FooterRow::Split { .. } if wide => 1,
            FooterRow::Split { .. } => 2,
        })
        .sum::<u16>();
    lines.max(1)
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, rows: &[FooterRow], look: &Look<'_>) {
    let wide = area.width >= WIDE_FOOTER;
    let mut y = area.y;
    for row in rows {
        match row {
            FooterRow::Full { text, role } => {
                let rect = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(styled(text, role, look)), rect);
                y = y.saturating_add(1);
            }
            FooterRow::Split {
                left,
                left_role,
                right,
                right_role,
                right_aligned,
            } if wide => {
                let rect = Rect::new(area.x, y, area.width, 1);
                let columns =
                    Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                        .split(rect);
                frame.render_widget(Paragraph::new(styled(left, left_role, look)), columns[0]);
                let right = if *right_aligned {
                    Paragraph::new(styled(right, right_role, look)).alignment(Alignment::Right)
                } else {
                    Paragraph::new(styled(right, right_role, look))
                };
                frame.render_widget(right, columns[1]);
                y = y.saturating_add(1);
            }
            FooterRow::Split {
                left,
                left_role,
                right,
                right_role,
                ..
            } => {
                let left_rect = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(styled(left, left_role, look)), left_rect);
                y = y.saturating_add(1);
                let right_rect = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(styled(right, right_role, look)), right_rect);
                y = y.saturating_add(1);
            }
        }
    }
}

fn styled(text: &str, role: Role, look: &Look<'_>) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), look.style(role)))
}

/// The footer rows, with the palette role of each cell.
///
/// Two rows, not six: the session's identity (`model · provider · effort`) and the
/// key hints, then the counters and the metrics the provider actually reported.
/// Labels are gone because the values speak for themselves, and a metric that was
/// never reported is left out instead of printing `unavailable` beside it. The
/// status is not here at all: it rides the prompt's own edge, where the eye
/// already is.
#[must_use]
pub fn footer_rows(app: &AppState) -> Vec<FooterRow> {
    let snapshot = &app.snapshot;
    let identity = identity_line(app);
    let usage = usage_summary(snapshot);
    let metrics = metrics_summary(app);

    let mut rows = vec![FooterRow::Split {
        left: identity,
        left_role: palette::role::SECONDARY,
        right: hints(app),
        right_role: palette::role::MUTED,
        right_aligned: true,
    }];

    match (usage.is_empty(), metrics.is_empty()) {
        // Nothing spent yet: the price and the window are the whole line, on the
        // left where the eye starts, not pushed to a far edge on their own.
        (true, false) => rows.push(FooterRow::Full {
            text: metrics,
            role: metrics_role(snapshot),
        }),
        (false, true) => rows.push(FooterRow::Full {
            text: usage,
            role: palette::role::TEXT,
        }),
        (false, false) => rows.push(FooterRow::Split {
            left: usage,
            left_role: palette::role::TEXT,
            right: metrics,
            right_role: metrics_role(snapshot),
            right_aligned: true,
        }),
        (true, true) => {}
    }

    // The mode is not derived from agent state: it belongs to whichever extension
    // offers modes, and the interface only reports it. `shift+tab` is the key that
    // cycles it, so the row teaches the binding where the user looks for it.
    if let Some(mode) = &app.mode {
        let description = if mode.description.is_empty() {
            String::new()
        } else {
            format!(" · {}", mode.description)
        };
        rows.push(FooterRow::Full {
            text: format!("{}{}  ⇧⇥ cycle", mode.name, description),
            role: palette::role::ACCENT,
        });
    }

    if snapshot.queues.steering > 0 || snapshot.queues.follow_up > 0 {
        rows.push(FooterRow::Full {
            text: format!(
                "{} queued {} steering / {} follow-up",
                app.icons.of(Icon::Queued),
                snapshot.queues.steering,
                snapshot.queues.follow_up
            ),
            role: palette::role::INFO,
        });
    }

    if let Some((name, error)) = app.extension_failure() {
        rows.push(FooterRow::Full {
            text: format!(
                "{} extension failed: {name} — {error}",
                app.icons.of(Icon::Error)
            ),
            role: palette::role::CRITICAL,
        });
    }
    if let Some(error) = &app.error {
        rows.push(FooterRow::Full {
            text: format!("{} error: {error}", app.icons.of(Icon::Error)),
            role: palette::role::ERROR,
        });
    }
    rows
}

/// `Glyph Cluster · Command Code · thinking medium`: one line for what is
/// answering, in the order the question is asked (model, provider, effort).
fn identity_line(app: &AppState) -> String {
    let snapshot = &app.snapshot;
    let Some(model) = &snapshot.model else {
        return "no model".to_string();
    };
    let provider = app.provider_name(model.id.provider.as_str());
    let mut line = format!("{} · {provider}", model.display_name);
    let effort = thinking_suffix(snapshot.thinking_level);
    if !effort.is_empty() {
        let _ = write!(line, " · thinking {}", snapshot.thinking_level.as_str());
    }
    line
}

/// The counters, compact and only when something ran: `↑ 12.3k · ↓ 4.5k · total 17k`.
fn usage_summary(snapshot: &harness_sdk::AgentSnapshot) -> String {
    let usage = &snapshot.usage;
    let cache = usage.cache_read.saturating_add(usage.cache_write);
    if usage.input == 0 && usage.output == 0 && cache == 0 && usage.total_tokens == 0 {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    if usage.input > 0 {
        parts.push(format!("↑ {}", format::compact(usage.input)));
    }
    if usage.output > 0 {
        parts.push(format!("↓ {}", format::compact(usage.output)));
    }
    if cache > 0 {
        parts.push(format!("cache {}", format::compact(cache)));
    }
    if usage.total_tokens > 0 {
        parts.push(format!("total {}", format::compact(usage.total_tokens)));
    }
    parts.join(" · ")
}

/// The metrics the provider reported: `ctx 12.3k/200k (6%) · free`.
fn metrics_summary(app: &AppState) -> String {
    let snapshot = &app.snapshot;
    let mut parts: Vec<String> = Vec::new();
    if let Some(context) = format::context_compact(&snapshot.context) {
        parts.push(format!("ctx {context}"));
    }
    let class = snapshot
        .model
        .as_ref()
        .map_or(CostClass::Unknown, |model| model.cost_class);
    if let Some(cost) = format::cost_compact(snapshot.usage.cost.as_ref(), class) {
        parts.push(cost);
    }
    if let Some(credits) = format::credits_compact(snapshot.credits.as_ref()) {
        parts.push(format!("{credits} left"));
    }
    parts.join(" · ")
}

/// A verified-free price is a success, a priced one is plain text; an unknown
/// price is not a warning here, because nothing claims a number it does not have.
fn metrics_role(snapshot: &harness_sdk::AgentSnapshot) -> Role {
    match snapshot
        .model
        .as_ref()
        .map_or(CostClass::Unknown, |model| model.cost_class)
    {
        CostClass::VerifiedFree => palette::role::SUCCESS,
        _ => palette::role::TEXT,
    }
}

/// The footer flattened, one line per rendered row on a narrow terminal.
#[must_use]
pub fn footer_text(app: &AppState) -> Vec<String> {
    let mut lines = Vec::new();
    for row in footer_rows(app) {
        match row {
            FooterRow::Full { text, .. } => lines.push(text),
            FooterRow::Split { left, right, .. } => {
                if right.is_empty() {
                    lines.push(left);
                } else {
                    lines.push(format!("{left}   {right}"));
                }
            }
        }
    }
    lines
}

/// ` · thinking high`, or nothing when no reasoning is requested.
fn thinking_suffix(level: harness_sdk::ThinkingLevel) -> String {
    if level == harness_sdk::ThinkingLevel::Off {
        String::new()
    } else {
        format!(" · thinking {}", level.as_str())
    }
}

fn hints(app: &AppState) -> String {
    if app.is_running() {
        crate::keys::running_hints()
    } else {
        crate::keys::short_hints()
    }
}

/// True when the transcript holds nothing worth scrolling: the landing panel is
/// shown instead of blank space.
#[must_use]
pub fn landing(app: &AppState) -> bool {
    app.snapshot.streaming_message.is_none()
        && app.snapshot.messages.len() <= 1
        && app.notices.is_empty()
}

/// The transcript, already wrapped to `width`.
#[must_use]
pub fn transcript_lines(app: &AppState, width: usize) -> Vec<Line<'static>> {
    let look = Look::new(app);
    let snapshot = &app.snapshot;
    let mut lines = banner(app, width, &look);

    if landing(app) {
        lines.extend(landing_lines(app, width, &look));
        return lines;
    }

    // A tool call and its result are one card, so a result already drawn with
    // its call is skipped when its own message comes around.
    let mut paired: BTreeSet<String> = BTreeSet::new();
    for message in snapshot.messages.iter().skip(1) {
        match message {
            Message::System(system) => {
                let text = system.text_content();
                if !text.trim().is_empty() {
                    push_block(
                        &mut lines,
                        &look,
                        design::block::NOTE,
                        look.icons.of(Icon::Note),
                        palette::role::MUTED,
                        &text,
                        width,
                    );
                }
            }
            Message::User(user) => {
                let text = user
                    .content
                    .iter()
                    .filter_map(Content::as_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                let (visible, chips) = attach::split(&text);
                push_block(
                    &mut lines,
                    &look,
                    design::block::USER,
                    look.icons.of(Icon::User),
                    palette::role::USER,
                    &visible,
                    width,
                );
                for chip in chips {
                    let (glyph, role) = if chip.dir {
                        (look.icons.of(Icon::Folder), palette::role::ATTACHMENT)
                    } else {
                        (look.icons.of(Icon::File), palette::role::ATTACHMENT)
                    };
                    push_block(
                        &mut lines,
                        &look,
                        design::block::ATTACHMENT,
                        glyph,
                        role,
                        &chip.label,
                        width,
                    );
                }
            }
            Message::Assistant(assistant) => {
                push_assistant(
                    &mut lines,
                    assistant,
                    width,
                    None,
                    &look,
                    Some(Pairing {
                        messages: &snapshot.messages,
                        paired: &mut paired,
                    }),
                );
            }
            Message::ToolResult(result) => {
                if paired.contains(&result.tool_call_id) {
                    continue;
                }
                push_tool_result(&mut lines, result, width, &look);
            }
        }
    }

    if let Some(partial) = &snapshot.streaming_message {
        push_assistant(&mut lines, partial, width, app.elapsed_secs(), &look, None);
    }

    for notice in &app.notices {
        push_block(
            &mut lines,
            &look,
            design::block::NOTE,
            look.icons.of(Icon::Note),
            palette::role::INFO,
            notice,
            width,
        );
    }
    lines
}

fn banner(app: &AppState, width: usize, look: &Look<'_>) -> Vec<Line<'static>> {
    let snapshot = &app.snapshot;
    let provider = snapshot.model.as_ref().map_or_else(
        || app.provider_summary(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = snapshot.model.as_ref().map_or_else(
        || "no model".to_string(),
        |model| model.display_name.clone(),
    );
    let cwd = app.root.display().to_string();

    let mut lines = Vec::new();
    push_with_style(
        &mut lines,
        look.icons.of(Icon::App),
        look.style(palette::role::PRIMARY),
        &format!(
            "own-harness {} · {provider} · {model}",
            env!("CARGO_PKG_VERSION")
        ),
        width,
    );
    push_with_style(
        &mut lines,
        look.icons.of(Icon::Cwd),
        look.style(palette::role::MUTED),
        &format!("{cwd} · /help commands · @path attaches files"),
        width,
    );
    lines.push(Line::from(""));
    lines
}

fn landing_lines(app: &AppState, width: usize, look: &Look<'_>) -> Vec<Line<'static>> {
    let snapshot = &app.snapshot;
    let mut lines = Vec::new();

    let section = |lines: &mut Vec<Line<'static>>, icon: Icon, title: &str| {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", look.icons.of(icon)),
                look.style(palette::role::ACCENT)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title.to_string(),
                look.style(palette::role::TEXT).add_modifier(Modifier::BOLD),
            ),
        ]));
    };
    let item = |lines: &mut Vec<Line<'static>>, text: &str| {
        push_with_style(lines, "", look.style(palette::role::MUTED), text, width);
    };

    lines.push(Line::from(""));
    section(&mut lines, Icon::Note, "getting started");
    item(
        &mut lines,
        "type a prompt and press ⏎ — the answer streams in place",
    );
    item(
        &mut lines,
        "@path attaches a file or directory: @Cargo.toml · @app/ · @src/main.rs",
    );
    item(
        &mut lines,
        "/reload re-runs the extensions · /help lists commands",
    );
    lines.push(Line::from(""));

    section(&mut lines, Icon::Keys, "keys");
    item(&mut lines, &crate::keys::all_hints());
    lines.push(Line::from(""));

    section(&mut lines, Icon::Context, "session");
    let provider = snapshot.model.as_ref().map_or_else(
        || app.provider_summary(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = snapshot.model.as_ref().map_or_else(
        || "no model selected — type /login to sign in, then /model".to_string(),
        |model| {
            let cost = match model.cost_class {
                CostClass::VerifiedFree => "verified free",
                CostClass::Priced => "priced",
                CostClass::Unknown => "price unknown",
            };
            format!(
                "{} · {} · context {} tokens",
                model.display_name,
                cost,
                format::tokens(model.context_window)
            )
        },
    );
    item(&mut lines, &format!("{provider} · {model}"));
    item(&mut lines, &format!("cwd {}", app.root.display()));
    let tools = if snapshot.tools.is_empty() {
        "no tools registered".to_string()
    } else {
        format!(
            "tools {}",
            snapshot
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let skills = app.snapshot.skills.len();
    if skills > 0 {
        let active = app
            .snapshot
            .skills
            .iter()
            .filter(|skill| skill.active)
            .count();
        item(
            &mut lines,
            &format!("skills {skills} installed · {active} active"),
        );
    }
    if !app.instructions.is_empty() {
        item(
            &mut lines,
            &format!("instructions {}", app.instructions.join(", ")),
        );
    }
    item(
        &mut lines,
        &format!(
            "{tools} · design {} · transcript {} message(s)",
            look.design.id(),
            snapshot.messages.len().saturating_sub(1)
        ),
    );
    lines
}

/// Where an assistant message can find the results of the calls it makes.
struct Pairing<'a, 'b> {
    messages: &'a [Message],
    /// Ids whose result has already been drawn inside its call's card.
    paired: &'b mut BTreeSet<String>,
}

/// The result of one call, when the transcript already holds it.
fn result_of<'a>(messages: &'a [Message], call: &ToolCall) -> Option<&'a ToolResultMessage> {
    messages.iter().find_map(|message| match message {
        Message::ToolResult(result) if result.tool_call_id == call.id => Some(result),
        _ => None,
    })
}

/// The header region of a tool card: what the agent asked the tool to do.
fn tool_input(call: &ToolCall) -> String {
    // `bash` is the common case: the command is the input, and repeating the
    // tool's own name in front of it would only add noise.
    if let Some(command) = call
        .arguments
        .get("command")
        .and_then(|value| value.as_str())
    {
        return format!("$ {command}");
    }
    format!("{}({})", call.name, call.arguments)
}

/// The body of a tool card: what the tool printed back.
fn tool_output(result: &ToolResultMessage) -> String {
    result
        .content
        .iter()
        .map(|content| match content {
            Content::Text(text) => text.text.clone(),
            Content::Image(_) => "[image]".to_string(),
            Content::Thinking(_) | Content::ToolCall(_) => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The footer region of a tool card: did it work, and how long it took.
fn tool_footer(result: Option<&ToolResultMessage>, look: &Look<'_>) -> String {
    let Some(result) = result else {
        return "running…".to_string();
    };
    let outcome = if result.is_error { "failed" } else { "done" };
    let glyph = if result.is_error {
        look.icons.of(Icon::Error)
    } else {
        look.icons.of(Icon::Check)
    };
    match result.duration_ms {
        Some(ms) => format!("{glyph} {outcome} in {ms} ms"),
        None => format!("{glyph} {outcome}"),
    }
}

/// Pushes one tool call and its result as a single card: the input in the
/// header, the output in the body, the status in the footer.
fn push_tool_block(
    lines: &mut Vec<Line<'static>>,
    call: &ToolCall,
    result: Option<&ToolResultMessage>,
    width: usize,
    look: &Look<'_>,
) {
    let role = palette::role::tool(&call.name);
    // A tool the palette does not name falls back to `tool`, then `text`.
    let color = if look.palette.spec(&role).is_some() {
        Style::default().fg(look.palette.color(&role))
    } else {
        look.style(palette::role::TOOL)
    };
    let body = result.map(tool_output).unwrap_or_default();
    let footer = tool_footer(result, look);
    push_block_styled(
        lines,
        look,
        design::block::TOOL,
        look.icons.of(Icon::Tool),
        color,
        &body,
        width,
        Details {
            title: Some(&call.name),
            header: Some(&tool_input(call)),
            footer: Some(&footer),
        },
    );
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn push_assistant(
    lines: &mut Vec<Line<'static>>,
    assistant: &AssistantMessage,
    width: usize,
    elapsed: Option<f64>,
    look: &Look<'_>,
    mut pairing: Option<Pairing<'_, '_>>,
) {
    let thinking = assistant.thinking_content();
    if !thinking.is_empty() {
        push_block(
            lines,
            look,
            design::block::THINKING,
            look.icons.of(Icon::Thinking),
            palette::role::THINKING,
            &thinking,
            width,
        );
    }
    for call in assistant.tool_calls() {
        let result = pairing
            .as_ref()
            .and_then(|pairing| result_of(pairing.messages, call));
        if result.is_some()
            && let Some(pairing) = pairing.as_mut()
        {
            pairing.paired.insert(call.id.clone());
        }
        push_tool_block(lines, call, result, width, look);
    }
    let text = assistant.text_content();
    if !text.is_empty() {
        push_block(
            lines,
            look,
            design::block::AGENT,
            look.icons.of(Icon::Agent),
            palette::role::AGENT,
            &text,
            width,
        );
    }
    if assistant.is_failure() {
        let message = assistant
            .error_message
            .clone()
            .unwrap_or_else(|| "request failed".to_string());
        push_block(
            lines,
            look,
            design::block::ERROR,
            look.icons.of(Icon::Error),
            palette::role::ERROR,
            &message,
            width,
        );
    }
    if let Some(elapsed) = elapsed {
        let frame = elapsed.max(0.0).round() as usize;
        let spinner = ["✻", "✶", "✷", "✸"][frame % 4];
        push_with_style(
            lines,
            "",
            look.style(palette::role::ACCENT),
            &format!("{spinner} streaming… {elapsed:.1}s"),
            width,
        );
    }
}

fn push_tool_result(
    lines: &mut Vec<Line<'static>>,
    result: &ToolResultMessage,
    width: usize,
    look: &Look<'_>,
) {
    // A tool result is a message the model reads, failed or not: the failure is
    // the color and the footer, never a local-only row. A result whose call is
    // not in the transcript still stands on its own.
    let text = tool_output(result);
    let (glyph, role) = if result.is_error {
        (look.icons.of(Icon::Error), palette::role::ERROR)
    } else {
        (look.icons.of(Icon::Result), palette::role::MUTED)
    };
    let footer = tool_footer(Some(result), look);
    push_block_styled(
        lines,
        look,
        design::block::RESULT,
        glyph,
        look.style(role),
        &text,
        width,
        Details {
            title: Some(&result.tool_name),
            header: None,
            footer: Some(&footer),
        },
    );
}

/// The dynamic parts of a block: a title the interface knows (a tool's name) and
/// one detail line (how long it took, whether it failed).
#[derive(Debug, Clone, Copy, Default)]
struct Details<'a> {
    /// Title in the card's top border (a tool's name).
    title: Option<&'a str>,
    /// The header region: what was asked for (a tool call's input).
    header: Option<&'a str>,
    /// The footer region: how it went (duration, status).
    footer: Option<&'a str>,
}

/// Pushes one block through the active design.
fn push_block(
    lines: &mut Vec<Line<'static>>,
    look: &Look<'_>,
    block_name: &str,
    marker: &str,
    role: Role,
    text: &str,
    width: usize,
) {
    push_block_styled(
        lines,
        look,
        block_name,
        marker,
        look.style(role),
        text,
        width,
        Details::default(),
    );
}

/// Pushes one block with an explicit body style (tool calls carry their own
/// `tool.<name>` color). The design decides the shape; the interface only
/// supplies the content, the glyph, the color and the width.
#[allow(clippy::too_many_arguments)]
fn push_block_styled(
    lines: &mut Vec<Line<'static>>,
    look: &Look<'_>,
    block_name: &str,
    marker: &str,
    style: Style,
    text: &str,
    width: usize,
    details: Details<'_>,
) {
    // The design may repaint the body and indent the block; the interface keeps
    // choosing the glyph, so the transcript stays icon-rich.
    let block = look.design.style(block_name);
    let style = block
        .and_then(|block| block.body_role.as_deref())
        .map_or(style, |role| Style::default().fg(look.palette.color(role)));
    let view = BlockView {
        kind: block_name,
        text,
        marker,
        style,
        width,
        palette: look.palette,
        icons: look.icons,
        indent: block.map_or(0, |block| block.indent),
        background: block.and_then(|block| block.background.as_deref()),
        title: details.title,
        header: details.header,
        footer: details.footer,
    };
    look.design.render(&view, lines);
}

/// Pushes one marker line with an explicit style. Used for chrome the design
/// does not own: the banner, the landing panel, the streaming indicator.
fn push_with_style(
    lines: &mut Vec<Line<'static>>,
    marker: &str,
    style: Style,
    text: &str,
    width: usize,
) {
    // One marker column plus a space, always: continuation lines keep the indent
    // so wrapped output stays aligned.
    let wrapped = wrap(text, width.saturating_sub(2));
    for (index, chunk) in wrapped.into_iter().enumerate() {
        let prefix = if index == 0 {
            if marker.is_empty() {
                Span::raw("  ")
            } else {
                Span::styled(format!("{marker} "), style.add_modifier(Modifier::BOLD))
            }
        } else {
            Span::raw("  ")
        };
        lines.push(Line::from(vec![prefix, Span::styled(chunk, style)]));
    }
}

/// One-line model description used by tests and headers.
#[must_use]
pub fn model_label(model: Option<&ModelInfo>) -> String {
    match model {
        Some(model) => format!("{} ({})", model.display_name, model.id.model),
        None => "none".to_string(),
    }
}

/// Context usage summary, exposed for tests.
#[must_use]
pub fn context_line(context: &ContextUsage) -> String {
    format::context(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_footer_stacks_pairs_on_a_narrow_terminal() {
        let rows = vec![
            FooterRow::Split {
                left: "a".into(),
                left_role: palette::role::TEXT,
                right: "b".into(),
                right_role: palette::role::MUTED,
                right_aligned: false,
            },
            FooterRow::Full {
                text: "c".into(),
                role: palette::role::TEXT,
            },
        ];
        assert_eq!(footer_height(&rows, 120), 2);
        assert_eq!(footer_height(&rows, 60), 3);
    }

    fn footer_app(snapshot: harness_sdk::AgentSnapshot) -> AppState {
        let mut app = AppState::with_root(snapshot, std::path::PathBuf::from("/tmp"));
        app.icons = IconPack::Ascii;
        app
    }

    fn model(display_name: &str) -> ModelInfo {
        ModelInfo {
            id: harness_sdk::ModelId::new("command-code", "stealth/glyph-cluster:free"),
            display_name: display_name.into(),
            cost_class: CostClass::VerifiedFree,
            ..ModelInfo::default()
        }
    }

    #[test]
    fn the_identity_line_reads_model_then_provider_then_effort() {
        let mut snapshot = harness_sdk::AgentSnapshot::empty();
        snapshot.model = Some(std::sync::Arc::new(model("Glyph Cluster")));
        snapshot.thinking_level = harness_sdk::ThinkingLevel::Medium;
        let app = footer_app(snapshot);
        let first = footer_text(&app).remove(0);
        assert!(
            first.starts_with("Glyph Cluster · command-code · thinking medium"),
            "labels are gone and the three facts share one line: {first:?}"
        );

        let mut off = harness_sdk::AgentSnapshot::empty();
        off.model = Some(std::sync::Arc::new(model("Glyph Cluster")));
        let app = footer_app(off);
        let first = footer_text(&app).remove(0);
        assert!(
            first.starts_with("Glyph Cluster · command-code") && !first.contains("thinking"),
            "no effort is claimed when reasoning is off: {first:?}"
        );
    }

    #[test]
    fn the_prompt_rule_is_captioned_when_the_input_is_not_boxed() {
        let mut snapshot = harness_sdk::AgentSnapshot::empty();
        snapshot.model = Some(std::sync::Arc::new(model("Glyph Cluster")));
        let app = footer_app(snapshot);
        let look = Look::new(&app);
        let line = prompt_edge(40, false, &app, &look);
        let text = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        assert_eq!(text.chars().count(), 40, "the rule fills its width: {text}");
        assert!(text.contains(" Idle "), "the status is captioned: {text}");
        assert!(
            !text.contains('╭') && !text.contains('╮'),
            "a bare rule has no corners: {text}"
        );
    }

    #[test]
    fn an_unknown_metric_takes_no_row_and_no_words() {
        let snapshot = harness_sdk::AgentSnapshot::empty();
        let app = footer_app(snapshot);
        let text = footer_text(&app).join("\n");
        assert!(
            !text.contains("unavailable"),
            "nothing reports a value it does not have: {text}"
        );
        assert!(
            text.contains("no model"),
            "the absence is stated once: {text}"
        );
    }

    #[test]
    fn counters_are_compact_and_land_beside_the_metrics() {
        let mut snapshot = harness_sdk::AgentSnapshot::empty();
        snapshot.model = Some(std::sync::Arc::new(model("Glyph Cluster")));
        snapshot.usage = harness_sdk::UsageTotals {
            input: 12_345,
            output: 4_500,
            cache_read: 3_000,
            cache_write: 0,
            total_tokens: 19_845,
            cost: None,
            ..harness_sdk::UsageTotals::default()
        };
        snapshot.context = ContextUsage {
            tokens: Some(12_345),
            context_window: 200_000,
            percent: Some(6.17),
        };
        let app = footer_app(snapshot);
        let rows = footer_text(&app);
        assert!(
            rows.iter().any(|row| row
                == "↑ 12.3k · ↓ 4.5k · cache 3k · total 19.8k   ctx 12.3k/200k (6%) · free"),
            "counters and metrics share one row: {rows:?}"
        );
    }
}
