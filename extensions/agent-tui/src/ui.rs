//! Rendering: conversation, input line, and the status/metrics panel.

use harness_api::{AssistantMessage, Content, ContextUsage, Message, ModelInfo, ToolResultMessage};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::app::AppState;
use crate::format;

const USER_COLOR: Color = Color::Cyan;
const ASSISTANT_COLOR: Color = Color::Green;
const TOOL_COLOR: Color = Color::Magenta;
const THINKING_COLOR: Color = Color::DarkGray;
const ERROR_COLOR: Color = Color::Red;
const LABEL_COLOR: Color = Color::DarkGray;
const NOTE_COLOR: Color = Color::Blue;

/// Draws the whole interface.
pub fn draw(frame: &mut Frame<'_>, app: &AppState) {
    let area = frame.area();
    let status_height = u16::try_from(status_lines(app).len() + 2).unwrap_or(9);
    let chunks = Layout::vertical([
        Constraint::Min(3),
        Constraint::Length(3),
        Constraint::Length(status_height),
    ])
    .split(area);

    draw_conversation(frame, chunks[0], app);
    draw_input(frame, chunks[1], app);
    draw_status(frame, chunks[2], app);
}

fn draw_conversation(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let width = usize::from(area.width.saturating_sub(2).max(10));
    let lines = conversation_with_notices(&app.snapshot, &app.notices, width, app.tick);
    let height = usize::from(area.height.saturating_sub(2));
    let offset = if app.scroll == usize::MAX {
        lines.len().saturating_sub(height)
    } else {
        app.scroll.min(lines.len().saturating_sub(1))
    };

    let paragraph = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" conversation "),
        )
        .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0));
    frame.render_widget(paragraph, area);
}

fn draw_input(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let status = if app.is_running() {
        "queues as steering"
    } else {
        "enter sends"
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" prompt · {status} · esc aborts · ctrl+q quits "));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let text = app.input.text();
    let line = Line::from(vec![
        Span::styled("> ", Style::default().fg(USER_COLOR)),
        Span::raw(text.clone()),
    ]);
    frame.render_widget(Paragraph::new(line), inner);

    let cursor = app.input.cursor();
    let x = inner
        .x
        .saturating_add(2)
        .saturating_add(u16::try_from(cursor).unwrap_or(u16::MAX));
    if x < inner.x.saturating_add(inner.width) {
        frame.set_cursor_position((x, inner.y));
    }
}

fn draw_status(frame: &mut Frame<'_>, area: Rect, app: &AppState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" status and metrics ");
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = status_lines(app)
        .into_iter()
        .map(Line::from)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// The status panel contents, as plain strings.
#[must_use]
pub fn status_lines(app: &AppState) -> Vec<String> {
    let snapshot = &app.snapshot;
    let provider = snapshot.model.as_ref().map_or_else(
        || "none".to_string(),
        |model| app.provider_name(model.id.provider.as_str()),
    );
    let model = match &snapshot.model {
        Some(model) => model.display_name.clone(),
        None => "none".to_string(),
    };

    let mut lines = vec![
        format!("Provider: {provider}          Model: {model}"),
        format!("Status: {}", app.status_text()),
        format::usage_line(&snapshot.usage),
        format!("Context: {}", format::context(&snapshot.context)),
        format!(
            "Estimated cost: {}          Account credits: {}",
            format::cost(
                snapshot.usage.cost.as_ref(),
                snapshot
                    .model
                    .as_ref()
                    .map_or(harness_api::CostClass::Unknown, |model| model.cost_class)
            ),
            format::credits(snapshot.credits.as_ref())
        ),
    ];

    let mut extras = Vec::new();
    if snapshot.queues.steering > 0 || snapshot.queues.follow_up > 0 {
        extras.push(format!(
            "queued: {} steering / {} follow-up",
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

/// Conversation lines, already wrapped to `width`.
#[must_use]
pub fn conversation_lines(
    snapshot: &harness_api::AgentSnapshot,
    width: usize,
    tick: usize,
) -> Vec<Line<'static>> {
    conversation_with_notices(snapshot, &[], width, tick)
}

/// Conversation lines including informational notices from slash commands.
#[must_use]
pub fn conversation_with_notices(
    snapshot: &harness_api::AgentSnapshot,
    snapshot_notices: &[String],
    width: usize,
    tick: usize,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();

    for message in snapshot.messages.iter().skip(1) {
        match message {
            Message::System(system) => {
                let text = system.text_content();
                if !text.trim().is_empty() {
                    push_block(&mut lines, "system", &text, LABEL_COLOR, width);
                }
            }
            Message::User(user) => {
                let text = user
                    .content
                    .iter()
                    .filter_map(Content::as_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                push_block(&mut lines, "you", &text, USER_COLOR, width);
            }
            Message::Assistant(assistant) => {
                push_assistant(&mut lines, assistant, width, false);
            }
            Message::ToolResult(result) => {
                push_tool_result(&mut lines, result, width);
            }
        }
    }

    if let Some(partial) = &snapshot.streaming_message {
        push_assistant(&mut lines, partial, width, true);
        let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"][tick % 8];
        lines.push(Line::from(Span::styled(
            format!("{spinner} streaming…"),
            Style::default().fg(THINKING_COLOR),
        )));
    }

    for notice in snapshot_notices {
        push_block(&mut lines, "note", notice, NOTE_COLOR, width);
    }

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "Type a prompt and press Enter, /help for commands.".to_string(),
            Style::default().fg(THINKING_COLOR),
        )));
    }
    lines
}

fn push_assistant(
    lines: &mut Vec<Line<'static>>,
    assistant: &AssistantMessage,
    width: usize,
    streaming: bool,
) {
    let text = assistant.text_content();
    let thinking = assistant.thinking_content();
    if !thinking.is_empty() {
        push_block(lines, "thinking", &thinking, THINKING_COLOR, width);
    }
    for call in assistant.tool_calls() {
        let arguments = call
            .arguments
            .as_object()
            .map_or_else(String::new, |_| call.arguments.to_string());
        let line = format!("→ {}({arguments})", call.name);
        for wrapped in wrap(&line, width.saturating_sub(2)) {
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(wrapped, Style::default().fg(TOOL_COLOR)),
            ]));
        }
    }
    if !text.is_empty() {
        let label = if streaming { "agent…" } else { "agent" };
        push_block(lines, label, &text, ASSISTANT_COLOR, width);
    }
    if assistant.is_failure() {
        let message = assistant
            .error_message
            .clone()
            .unwrap_or_else(|| "request failed".to_string());
        push_block(lines, "error", &message, ERROR_COLOR, width);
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
    let label = if result.is_error {
        "tool error"
    } else {
        "tool result"
    };
    let color = if result.is_error {
        ERROR_COLOR
    } else {
        THINKING_COLOR
    };
    push_block(lines, label, &text, color, width);
}

fn push_block(lines: &mut Vec<Line<'static>>, label: &str, text: &str, color: Color, width: usize) {
    let wrapped = wrap(text, width.saturating_sub(2));
    for (index, chunk) in wrapped.into_iter().enumerate() {
        let prefix = if index == 0 {
            Span::styled(
                format!("{label:<8} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::raw("         ")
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
