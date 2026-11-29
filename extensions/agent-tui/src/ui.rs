//! Rendering: a Claude-Code-style transcript, a single prompt line, and a
//! metrics footer, drawn with the selected glyph pack.
//!
//! The interface tries to use the whole screen: an empty transcript shows a
//! landing panel instead of a void, the footer lays its pairs out in two columns
//! when the terminal is wide enough, and the completion list grows with the
//! number of candidates.

use harness_api::{
    AssistantMessage, Content, ContextUsage, CostClass, Message, ModelInfo, ToolResultMessage,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::app::AppState;
use crate::attach;
use crate::format;
use crate::icons::{Icon, IconPack};

const USER_COLOR: Color = Color::Cyan;
const AGENT_COLOR: Color = Color::Green;
const TOOL_COLOR: Color = Color::Magenta;
const MUTED: Color = Color::DarkGray;
const ERROR_COLOR: Color = Color::Red;
const NOTE_COLOR: Color = Color::Blue;
const HINT_COLOR: Color = Color::DarkGray;
const ACCENT: Color = Color::Yellow;

/// Below this width the footer stacks its pairs instead of using two columns.
const WIDE_FOOTER: u16 = 96;
/// Height the completion list may grow to.
const COMPLETION_ROWS: usize = 14;

/// One footer row: either full width or a left/right pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FooterRow {
    /// A single line spanning the terminal.
    Full(String),
    /// A pair, shown side by side on a wide terminal.
    Split {
        /// Left column.
        left: String,
        /// Right column.
        right: String,
        /// Right-align the right column (used for key hints).
        right_aligned: bool,
    },
}

/// Draws the whole interface.
pub fn draw(frame: &mut Frame<'_>, app: &AppState) {
    let area = frame.area();
    let rows = footer_rows(app);
    let footer_height = footer_height(&rows, area.width);

    let chunks = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(footer_height),
    ])
    .split(area);

    draw_conversation(frame, chunks[0], app);
    draw_rule(frame, chunks[1]);
    draw_input(frame, chunks[2], app);
    draw_rule(frame, chunks[3]);
    draw_footer(frame, chunks[4], &rows);
    draw_completion(frame, chunks[2], app);
}

fn draw_rule(frame: &mut Frame<'_>, area: Rect) {
    let rule = "─".repeat(usize::from(area.width));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(rule, Style::default().fg(MUTED)))),
        area,
    );
}

fn draw_conversation(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let width = usize::from(area.width.saturating_sub(1).max(10));
    let mut lines = transcript_lines(app, width);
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
    } else if app.scroll == usize::MAX {
        lines.len().saturating_sub(height)
    } else {
        app.scroll.min(lines.len().saturating_sub(1))
    };

    let paragraph = Paragraph::new(lines).scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn draw_input(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let (marker, style) = if app.is_running() {
        (app.icons.of(Icon::Thinking), Style::default().fg(ACCENT))
    } else {
        ("❯", Style::default().fg(USER_COLOR))
    };
    let line = Line::from(vec![
        Span::styled(format!("{marker} "), style.add_modifier(Modifier::BOLD)),
        Span::raw(app.input.text()),
    ]);
    frame.render_widget(Paragraph::new(line), area);

    let x = area
        .x
        .saturating_add(2)
        .saturating_add(u16::try_from(app.input.cursor()).unwrap_or(u16::MAX));
    if x < area.x.saturating_add(area.width) {
        frame.set_cursor_position((x, area.y));
    }
}

fn draw_completion(frame: &mut Frame<'_>, input: Rect, app: &AppState) {
    let Some(completion) = &app.completion else {
        return;
    };
    if completion.candidates.is_empty() {
        return;
    }
    let icons = app.icons;
    let rows = completion.candidates.len().min(COMPLETION_ROWS);
    let height = u16::try_from(rows).unwrap_or(8) + 2;
    // Half the terminal, so long paths fit; never wider than the screen allows.
    let width = (input.width / 2)
        .clamp(28, 72)
        .min(input.width.saturating_sub(1).max(20));
    let y = input.y.saturating_sub(height);
    let area = Rect::new(input.x, y, width, height);

    let items = completion
        .candidates
        .iter()
        .take(rows)
        .map(|candidate| {
            let is_dir = candidate.ends_with('/');
            let (glyph, color) = if is_dir {
                (icons.of(Icon::Folder), USER_COLOR)
            } else {
                (icons.of(Icon::File), MUTED)
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{glyph} "), Style::default().fg(color)),
                Span::styled(candidate.clone(), Style::default()),
            ]))
        })
        .collect::<Vec<_>>();

    let hidden = completion.candidates.len().saturating_sub(rows);
    let title = if hidden > 0 {
        format!(" @path · {hidden} more ")
    } else {
        format!(" @path · {} · ⇥ complete ", completion.candidates.len())
    };
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED))
                .title(Span::styled(title, Style::default().fg(HINT_COLOR))),
        )
        .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::Reset));
    let mut state = ListState::default();
    state.select(Some(completion.selected.min(rows.saturating_sub(1))));
    frame.render_widget(Clear, area);
    frame.render_stateful_widget(list, area, &mut state);
}

fn footer_height(rows: &[FooterRow], width: u16) -> u16 {
    let wide = width >= WIDE_FOOTER;
    let lines = rows
        .iter()
        .map(|row| match row {
            FooterRow::Full(_) => 1,
            FooterRow::Split { .. } if wide => 1,
            FooterRow::Split { .. } => 2,
        })
        .sum::<u16>();
    lines.max(1)
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, rows: &[FooterRow]) {
    let wide = area.width >= WIDE_FOOTER;
    let mut y = area.y;
    for row in rows {
        match row {
            FooterRow::Full(text) => {
                let rect = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(styled_line(text)), rect);
                y = y.saturating_add(1);
            }
            FooterRow::Split {
                left,
                right,
                right_aligned,
            } if wide => {
                let rect = Rect::new(area.x, y, area.width, 1);
                let columns =
                    Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                        .split(rect);
                frame.render_widget(Paragraph::new(styled_line(left)), columns[0]);
                let right = if *right_aligned {
                    Paragraph::new(styled_line(right)).alignment(Alignment::Right)
                } else {
                    Paragraph::new(styled_line(right))
                };
                frame.render_widget(right, columns[1]);
                y = y.saturating_add(1);
            }
            FooterRow::Split { left, right, .. } => {
                let left_rect = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(styled_line(left)), left_rect);
                y = y.saturating_add(1);
                let right_rect = Rect::new(area.x, y, area.width, 1);
                frame.render_widget(Paragraph::new(styled_line(right)), right_rect);
                y = y.saturating_add(1);
            }
        }
    }
}

fn styled_line(text: &str) -> Line<'static> {
    let style = if text.starts_with("error:") || text.contains("failed:") {
        Style::default().fg(ERROR_COLOR)
    } else if text.contains("Status:") {
        Style::default().fg(HINT_COLOR)
    } else {
        Style::default()
    };
    Line::from(Span::styled(text.to_string(), style))
}

/// The footer rows, as plain strings.
#[must_use]
pub fn footer_rows(app: &AppState) -> Vec<FooterRow> {
    let snapshot = &app.snapshot;
    let icons = app.icons;
    let provider = snapshot.model.as_ref().map_or_else(
        || "none".to_string(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = snapshot
        .model
        .as_ref()
        .map_or_else(|| "none".to_string(), |model| model.display_name.clone());

    let status_icon = match snapshot.status {
        harness_api::AgentStatus::Idle => Icon::StatusIdle,
        harness_api::AgentStatus::Streaming => Icon::StatusStreaming,
        harness_api::AgentStatus::ExecutingTools => Icon::StatusTools,
        harness_api::AgentStatus::Error => Icon::StatusError,
    };

    let mut rows = vec![
        FooterRow::Split {
            left: format!("{} Status: {}", icons.of(status_icon), app.status_text()),
            right: hints(app).to_string(),
            right_aligned: true,
        },
        FooterRow::Split {
            left: format!("{} Provider: {provider}", icons.of(Icon::Provider)),
            right: format!("{} Model: {model}", icons.of(Icon::Model)),
            right_aligned: false,
        },
        FooterRow::Full(usage_line(icons, snapshot)),
        FooterRow::Split {
            left: format!(
                "{} Context: {}",
                icons.of(Icon::Context),
                format::context(&snapshot.context)
            ),
            right: format!(
                "{} Estimated cost: {}",
                icons.of(Icon::Cost),
                format::cost(
                    snapshot.usage.cost.as_ref(),
                    snapshot
                        .model
                        .as_ref()
                        .map_or(CostClass::Unknown, |model| model.cost_class)
                )
            ),
            right_aligned: false,
        },
        FooterRow::Split {
            left: format!(
                "{} Account credits: {}",
                icons.of(Icon::Credits),
                format::credits(snapshot.credits.as_ref())
            ),
            right: if snapshot.queues.steering > 0 || snapshot.queues.follow_up > 0 {
                format!(
                    "{} Queued {} steering / {} follow-up",
                    icons.of(Icon::Queued),
                    snapshot.queues.steering,
                    snapshot.queues.follow_up
                )
            } else {
                String::new()
            },
            right_aligned: false,
        },
    ];

    if let Some((name, error)) = app.extension_failure() {
        rows.push(FooterRow::Full(format!(
            "{} extension failed: {name} — {error}",
            icons.of(Icon::Error)
        )));
    }
    if let Some(error) = &app.error {
        rows.push(FooterRow::Full(format!(
            "{} error: {error}",
            icons.of(Icon::Error)
        )));
    }
    rows
}

/// The footer flattened, one line per rendered row on a narrow terminal.
#[must_use]
pub fn footer_text(app: &AppState) -> Vec<String> {
    let mut lines = Vec::new();
    for row in footer_rows(app) {
        match row {
            FooterRow::Full(text) => lines.push(text),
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

fn usage_line(icons: IconPack, snapshot: &harness_api::AgentSnapshot) -> String {
    let usage = &snapshot.usage;
    format!(
        "{} Input {}   {} Output {}   {} Cache read {}   {} Cache write {}   {} Total {}",
        icons.of(Icon::Input),
        format::tokens(usage.input),
        icons.of(Icon::Output),
        format::tokens(usage.output),
        icons.of(Icon::CacheRead),
        format::tokens(usage.cache_read),
        icons.of(Icon::CacheWrite),
        format::tokens(usage.cache_write),
        icons.of(Icon::Total),
        format::tokens(usage.total_tokens),
    )
}

fn hints(app: &AppState) -> &'static str {
    if app.is_running() {
        "⇥ complete · esc interrupt · ctrl+q quit"
    } else {
        "⏎ send · ⇥ complete · ctrl+e newest · ctrl+q quit"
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
    let snapshot = &app.snapshot;
    let icons = app.icons;
    let mut lines = banner(app, width);

    if landing(app) {
        lines.extend(landing_lines(app, width));
        return lines;
    }

    for message in snapshot.messages.iter().skip(1) {
        match message {
            Message::System(system) => {
                let text = system.text_content();
                if !text.trim().is_empty() {
                    push_marked(&mut lines, icons.of(Icon::Note), MUTED, &text, width);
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
                push_marked(
                    &mut lines,
                    icons.of(Icon::User),
                    USER_COLOR,
                    &visible,
                    width,
                );
                for chip in chips {
                    let glyph = if chip.dir {
                        icons.of(Icon::Folder)
                    } else {
                        icons.of(Icon::File)
                    };
                    push_marked(&mut lines, glyph, MUTED, &chip.label, width);
                }
            }
            Message::Assistant(assistant) => {
                push_assistant(&mut lines, assistant, width, None, icons);
            }
            Message::ToolResult(result) => {
                push_tool_result(&mut lines, result, width, icons);
            }
        }
    }

    if let Some(partial) = &snapshot.streaming_message {
        push_assistant(&mut lines, partial, width, app.elapsed_secs(), icons);
    }

    for notice in &app.notices {
        push_marked(&mut lines, icons.of(Icon::Note), NOTE_COLOR, notice, width);
    }
    lines
}

fn banner(app: &AppState, width: usize) -> Vec<Line<'static>> {
    let icons = app.icons;
    let snapshot = &app.snapshot;
    let provider = snapshot.model.as_ref().map_or_else(
        || "no provider".to_string(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = snapshot.model.as_ref().map_or_else(
        || "no model".to_string(),
        |model| model.display_name.clone(),
    );
    let cwd = app.root.display().to_string();

    let mut lines = Vec::new();
    push_marked(
        &mut lines,
        icons.of(Icon::App),
        AGENT_COLOR,
        &format!(
            "own-harness {} · {provider} · {model}",
            env!("CARGO_PKG_VERSION")
        ),
        width,
    );
    push_marked(
        &mut lines,
        icons.of(Icon::Cwd),
        MUTED,
        &format!("{cwd} · /help commands · @path attaches files"),
        width,
    );
    lines.push(Line::from(""));
    lines
}

fn landing_lines(app: &AppState, width: usize) -> Vec<Line<'static>> {
    let icons = app.icons;
    let snapshot = &app.snapshot;
    let mut lines = Vec::new();

    let section = |lines: &mut Vec<Line<'static>>, icon: Icon, title: &str| {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{} ", icons.of(icon)),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title.to_string(),
                Style::default()
                    .fg(Color::Reset)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    };
    let item = |lines: &mut Vec<Line<'static>>, text: &str| {
        push_marked(lines, "", MUTED, text, width);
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
    item(
        &mut lines,
        "⇥ complete · ⏎ send · esc interrupt · ctrl+u clear · ctrl+e newest · ctrl+q quit",
    );
    lines.push(Line::from(""));

    section(&mut lines, Icon::Context, "session");
    let provider = snapshot.model.as_ref().map_or_else(
        || "no provider".to_string(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = snapshot.model.as_ref().map_or_else(
        || "no model registered — see the extension status below".to_string(),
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
    item(
        &mut lines,
        &format!(
            "cwd {} · transcript {} message(s)",
            app.root.display(),
            snapshot.messages.len().saturating_sub(1)
        ),
    );
    lines
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn push_assistant(
    lines: &mut Vec<Line<'static>>,
    assistant: &AssistantMessage,
    width: usize,
    elapsed: Option<f64>,
    icons: IconPack,
) {
    let thinking = assistant.thinking_content();
    if !thinking.is_empty() {
        push_marked(lines, icons.of(Icon::Thinking), MUTED, &thinking, width);
    }
    for call in assistant.tool_calls() {
        let line = format!("{}({})", call.name, call.arguments);
        push_marked(lines, icons.of(Icon::Tool), TOOL_COLOR, &line, width);
    }
    let text = assistant.text_content();
    if !text.is_empty() {
        push_marked(lines, icons.of(Icon::Agent), AGENT_COLOR, &text, width);
    }
    if assistant.is_failure() {
        let message = assistant
            .error_message
            .clone()
            .unwrap_or_else(|| "request failed".to_string());
        push_marked(lines, icons.of(Icon::Error), ERROR_COLOR, &message, width);
    }
    if let Some(elapsed) = elapsed {
        let frame = elapsed.max(0.0).round() as usize;
        let spinner = ["✻", "✶", "✷", "✸"][frame % 4];
        push_marked(
            lines,
            "",
            MUTED,
            &format!("{spinner} streaming… {elapsed:.1}s"),
            width,
        );
    }
}

fn push_tool_result(
    lines: &mut Vec<Line<'static>>,
    result: &ToolResultMessage,
    width: usize,
    icons: IconPack,
) {
    let text = result
        .content
        .iter()
        .map(|content| match content {
            Content::Text(text) => text.text.clone(),
            Content::Image(_) => "[image]".to_string(),
            Content::Thinking(_) | Content::ToolCall(_) => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let color = if result.is_error { ERROR_COLOR } else { MUTED };
    let glyph = if result.is_error {
        icons.of(Icon::Error)
    } else {
        icons.of(Icon::Result)
    };
    push_marked(lines, glyph, color, &text, width);
}

/// Pushes one marked block: marker on the first line, two spaces after.
fn push_marked(
    lines: &mut Vec<Line<'static>>,
    marker: &str,
    color: Color,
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
                Span::styled(
                    format!("{marker} "),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                )
            }
        } else {
            Span::raw("  ")
        };
        lines.push(Line::from(vec![
            prefix,
            Span::styled(chunk, Style::default().fg(color)),
        ]));
    }
}

/// Wraps text on word boundaries (and hard-breaks long words).
#[must_use]
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut out = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw_line.split_whitespace() {
            let mut word = word;
            while word.chars().count() > width {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                let (head, tail) = split_at_chars(word, width);
                out.push(head.to_string());
                word = tail;
            }
            if current.is_empty() {
                current.push_str(word);
            } else if current.chars().count() + 1 + word.chars().count() <= width {
                current.push(' ');
                current.push_str(word);
            } else {
                out.push(std::mem::take(&mut current));
                current.push_str(word);
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn split_at_chars(text: &str, at: usize) -> (&str, &str) {
    let mut boundary = 0;
    for (count, (index, character)) in text.char_indices().enumerate() {
        if count == at {
            boundary = index;
            break;
        }
        boundary = index + character.len_utf8();
    }
    text.split_at(boundary)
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
    fn wrapping_respects_the_width() {
        let wrapped = wrap("one two three four five", 9);
        assert!(wrapped.iter().all(|line| line.chars().count() <= 9));
        assert_eq!(wrapped, vec!["one two", "three", "four five"]);
    }

    #[test]
    fn wrapping_hard_breaks_long_words() {
        let wrapped = wrap("supercalifragilistic", 8);
        assert!(wrapped.iter().all(|line| line.chars().count() <= 8));
        assert_eq!(wrapped.concat(), "supercalifragilistic");
    }

    #[test]
    fn wrapping_handles_unicode() {
        let wrapped = wrap("héllo wörld ünïcode", 6);
        for line in &wrapped {
            assert!(line.chars().count() <= 6);
        }
        assert!(wrapped.join(" ").contains("wörld"));
    }

    #[test]
    fn empty_paragraphs_survive() {
        assert_eq!(wrap("a\n\nb", 20), vec!["a", "", "b"]);
    }

    #[test]
    fn the_footer_stacks_pairs_on_a_narrow_terminal() {
        let rows = vec![
            FooterRow::Split {
                left: "a".into(),
                right: "b".into(),
                right_aligned: false,
            },
            FooterRow::Full("c".into()),
        ];
        assert_eq!(footer_height(&rows, 120), 2);
        assert_eq!(footer_height(&rows, 60), 3);
    }
}
