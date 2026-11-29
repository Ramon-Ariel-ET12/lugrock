//! Rendering: a Claude-Code-style transcript, a single prompt line, and a
//! compact metrics footer.
//!
//! The transcript uses role markers instead of labels and frames: `>` for the
//! user, `⏺` for the agent, `✻` for reasoning, `⎿` for tool output, `✗` for
//! failures. Attachments render as one dim summary line, never as the pasted
//! file. Below the prompt line sit the status and metrics the brief requires.

use harness_api::{
    AssistantMessage, Content, ContextUsage, CostClass, Message, ModelInfo, ToolResultMessage,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::app::AppState;
use crate::attach;
use crate::format;

const USER_COLOR: Color = Color::Cyan;
const AGENT_COLOR: Color = Color::Green;
const TOOL_COLOR: Color = Color::Magenta;
const MUTED: Color = Color::DarkGray;
const ERROR_COLOR: Color = Color::Red;
const NOTE_COLOR: Color = Color::Blue;
const HINT_COLOR: Color = Color::DarkGray;

const USER_MARK: &str = ">";
const AGENT_MARK: &str = "⏺";
const THINKING_MARK: &str = "✻";
const TOOL_RESULT_MARK: &str = "⎿";
const ERROR_MARK: &str = "✗";
const NOTE_MARK: &str = "·";
const BANNER_MARK: &str = "✻";

/// Draws the whole interface.
pub fn draw(frame: &mut Frame<'_>, app: &AppState) {
    let area = frame.area();
    let footer = footer_lines(app);
    let footer_height = u16::try_from(footer.len()).unwrap_or(6);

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
    draw_footer(frame, chunks[4], &footer);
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
    let lines = transcript_lines(app, width);
    let height = usize::from(area.height);
    let offset = if app.scroll == usize::MAX {
        lines.len().saturating_sub(height)
    } else {
        app.scroll.min(lines.len().saturating_sub(1))
    };
    let paragraph = Paragraph::new(lines).scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn draw_input(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let marker = if app.is_running() {
        THINKING_MARK
    } else {
        USER_MARK
    };
    let style = if app.is_running() {
        Style::default().fg(MUTED)
    } else {
        Style::default().fg(USER_COLOR)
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
    let rows = completion.candidates.len().min(8);
    let height = u16::try_from(rows).unwrap_or(8) + 2;
    let width = input.width.saturating_sub(2).clamp(20, 72);
    let y = input.y.saturating_sub(height);
    let area = Rect::new(input.x, y, width, height);

    let items = completion
        .candidates
        .iter()
        .take(rows)
        .map(|candidate| {
            let is_dir = candidate.ends_with('/');
            ListItem::new(Line::from(vec![
                Span::styled(
                    if is_dir { "▸ " } else { "  " },
                    Style::default().fg(if is_dir { USER_COLOR } else { MUTED }),
                ),
                Span::styled(candidate.clone(), Style::default()),
            ]))
        })
        .collect::<Vec<_>>();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED))
                .title(Span::styled(" @path ", Style::default().fg(HINT_COLOR))),
        )
        .highlight_style(Style::default().bg(Color::DarkGray).fg(Color::Reset));
    let mut state = ListState::default();
    state.select(Some(completion.selected.min(rows.saturating_sub(1))));
    frame.render_widget(Clear, area);
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, lines: &[String]) {
    let styled = lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let style = if index == 0 {
                Style::default().fg(HINT_COLOR)
            } else if line.starts_with("error:") || line.starts_with("extension failed:") {
                Style::default().fg(ERROR_COLOR)
            } else {
                Style::default()
            };
            Line::from(Span::styled(line.clone(), style))
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(styled), area);
}

/// The footer contents, as plain strings.
#[must_use]
pub fn footer_lines(app: &AppState) -> Vec<String> {
    let snapshot = &app.snapshot;
    let provider = snapshot.model.as_ref().map_or_else(
        || "none".to_string(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = snapshot
        .model
        .as_ref()
        .map_or_else(|| "none".to_string(), |model| model.display_name.clone());

    let hints = if app.is_running() {
        format!(
            "Status: {}   esc interrupt · ⇥ complete · ctrl+q quit",
            app.status_text()
        )
    } else {
        format!(
            "Status: {}   ⏎ send · ⇥ complete · ctrl+e newest · ctrl+q quit",
            app.status_text()
        )
    };

    let mut lines = vec![
        hints,
        format!("Provider: {provider}   Model: {model}"),
        format::usage_line(&snapshot.usage),
        format!(
            "Context: {}   Estimated cost: {}   Account credits: {}",
            format::context(&snapshot.context),
            format::cost(
                snapshot.usage.cost.as_ref(),
                snapshot
                    .model
                    .as_ref()
                    .map_or(CostClass::Unknown, |model| { model.cost_class })
            ),
            format::credits(snapshot.credits.as_ref())
        ),
    ];

    let mut extras = Vec::new();
    if snapshot.queues.steering > 0 || snapshot.queues.follow_up > 0 {
        extras.push(format!(
            "queued {} steering / {} follow-up",
            snapshot.queues.steering, snapshot.queues.follow_up
        ));
    }
    if let Some((name, error)) = app.extension_failure() {
        extras.push(format!("extension failed: {name} — {error}"));
    }
    if let Some(error) = &app.error {
        extras.push(format!("error: {error}"));
    }
    if !extras.is_empty() {
        lines.push(extras.join("   "));
    }
    lines
}

/// The transcript, already wrapped to `width`.
#[must_use]
pub fn transcript_lines(app: &AppState, width: usize) -> Vec<Line<'static>> {
    let snapshot = &app.snapshot;
    let mut lines = banner(app, width);

    for message in snapshot.messages.iter().skip(1) {
        match message {
            Message::System(system) => {
                let text = system.text_content();
                if !text.trim().is_empty() {
                    push_marked(&mut lines, NOTE_MARK, MUTED, &text, width);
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
                push_marked(&mut lines, USER_MARK, USER_COLOR, &visible, width);
                for chip in chips {
                    push_marked(&mut lines, TOOL_RESULT_MARK, MUTED, &chip, width);
                }
            }
            Message::Assistant(assistant) => push_assistant(&mut lines, assistant, width, None),
            Message::ToolResult(result) => push_tool_result(&mut lines, result, width),
        }
    }

    if let Some(partial) = &snapshot.streaming_message {
        push_assistant(&mut lines, partial, width, app.elapsed_secs());
    }

    for notice in &app.notices {
        push_marked(&mut lines, NOTE_MARK, NOTE_COLOR, notice, width);
    }

    if lines.is_empty() {
        push_marked(
            &mut lines,
            NOTE_MARK,
            MUTED,
            "type a prompt and press enter — /help lists commands",
            width,
        );
    }
    lines
}

fn banner(app: &AppState, width: usize) -> Vec<Line<'static>> {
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
        BANNER_MARK,
        AGENT_COLOR,
        &format!("own-harness · {provider} · {model}"),
        width,
    );
    push_marked(
        &mut lines,
        "",
        MUTED,
        &format!("cwd {cwd} · /help commands · @path attaches files"),
        width,
    );
    lines.push(Line::from(""));
    lines
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn push_assistant(
    lines: &mut Vec<Line<'static>>,
    assistant: &AssistantMessage,
    width: usize,
    elapsed: Option<f64>,
) {
    let thinking = assistant.thinking_content();
    if !thinking.is_empty() {
        push_marked(lines, THINKING_MARK, MUTED, &thinking, width);
    }
    for call in assistant.tool_calls() {
        let line = format!("{}({})", call.name, call.arguments);
        push_marked(lines, AGENT_MARK, TOOL_COLOR, &line, width);
    }
    let text = assistant.text_content();
    if !text.is_empty() {
        push_marked(lines, AGENT_MARK, AGENT_COLOR, &text, width);
    }
    if assistant.is_failure() {
        let message = assistant
            .error_message
            .clone()
            .unwrap_or_else(|| "request failed".to_string());
        push_marked(lines, ERROR_MARK, ERROR_COLOR, &message, width);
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

fn push_tool_result(lines: &mut Vec<Line<'static>>, result: &ToolResultMessage, width: usize) {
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
    push_marked(lines, TOOL_RESULT_MARK, color, &text, width);
}

/// Pushes one marked block: the marker on the first line, two spaces after.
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
}
