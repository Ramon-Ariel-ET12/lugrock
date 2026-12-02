//! A human-readable dump of what the harness sends to the model.
//!
//! The snapshot holds everything a request is built from: the system prompt and
//! its named sections, the tool declarations, and the transcript. Rendering it as
//! markdown answers the question "what is the agent actually told?" without a
//! packet capture, and it stays honest because it reads the same state the
//! provider request is built from.

use std::fmt::Write as _;

use harness_api::{AgentSnapshot, Content, Message, ToolDeclaration};

/// Renders the current request as markdown.
///
/// Deterministic: no timestamps and no clock, so two calls on the same snapshot
/// produce the same text and a test can assert on it.
#[must_use]
pub fn request_markdown(snapshot: &AgentSnapshot) -> String {
    // With a checkpoint the request is not the raw transcript: the covered prefix
    // is replaced by its summary message. A dump that showed the raw transcript
    // would be lying about what the model receives.
    let projected = projected_messages(snapshot);
    let messages: &[Message] = projected.as_deref().unwrap_or(&snapshot.messages);
    let mut out = String::new();
    out.push_str("# Request\n\n");
    out.push_str("What the harness sends to the model right now: the system prompt\n");
    out.push_str("with its named sections, the tool declarations, and the transcript.\n\n");

    let model = snapshot
        .model
        .as_ref()
        .map_or_else(|| "none".to_string(), |model| model.id.to_string());
    let _ = writeln!(out, "- **model**: `{model}`");
    let _ = writeln!(
        out,
        "- **thinking level**: `{}`",
        snapshot.thinking_level.as_str()
    );
    let _ = writeln!(
        out,
        "- **context**: {} of {} tokens",
        snapshot
            .context
            .tokens
            .map_or_else(|| "unavailable".to_string(), |tokens| tokens.to_string()),
        if snapshot.context.context_window == 0 {
            "unknown".to_string()
        } else {
            snapshot.context.context_window.to_string()
        }
    );
    let _ = writeln!(
        out,
        "- **messages**: {} ({} tool result(s))",
        messages.len(),
        messages
            .iter()
            .filter(|message| matches!(message, Message::ToolResult(_)))
            .count()
    );
    if let Some(compaction) = &snapshot.compaction {
        let _ = writeln!(
            out,
            "- **compaction**: generation {}, {} message(s) summarized, {} kept verbatim",
            compaction.generation, compaction.covered_messages, compaction.kept_messages
        );
    }
    out.push('\n');

    render_system(&mut out, messages);
    render_tools(&mut out, &snapshot.tools);
    render_transcript(&mut out, messages);
    render_usage(&mut out, snapshot);
    out
}

/// The request projection the runtime uses, derived from the snapshot.
fn projected_messages(snapshot: &AgentSnapshot) -> Option<Vec<Message>> {
    let compaction = snapshot.compaction.as_ref()?;
    let covered = compaction.covered_messages;
    if covered == 0 || 1 + covered >= snapshot.messages.len() {
        return None;
    }
    let mut projected = Vec::with_capacity(snapshot.messages.len() - covered);
    projected.push(snapshot.messages[0].clone());
    projected.push(Message::User(harness_api::UserMessage::text(
        harness_api::SUMMARY_OPEN.to_string()
            + "\n"
            + &compaction.summary
            + "\n"
            + harness_api::SUMMARY_CLOSE,
        harness_api::now_millis(),
    )));
    projected.extend_from_slice(&snapshot.messages[1 + covered..]);
    Some(projected)
}

fn render_system(out: &mut String, messages: &[Message]) {
    // The leading system message plus every later one: a reload or a tool-loadout
    // change appends a system message carrying only sections, and those are part
    // of what the model reads.
    let mut first = true;
    for message in messages {
        let Message::System(system) = message else {
            continue;
        };
        if first {
            out.push_str("## System prompt\n\n");
            for block in &system.content {
                let text = block.text.trim();
                if !text.is_empty() {
                    out.push_str("```text\n");
                    out.push_str(text);
                    out.push_str("\n```\n\n");
                }
            }
            first = false;
        } else {
            out.push_str("## Later system message\n\n");
        }
        for (name, text) in &system.sections {
            let _ = writeln!(out, "### Section `{name}`\n");
            if text.trim().is_empty() {
                out.push_str("_(removed)_\n\n");
                continue;
            }
            out.push_str("```text\n");
            out.push_str(text.trim_end());
            out.push_str("\n```\n\n");
        }
        if !system.tools_added.is_empty() {
            let _ = writeln!(
                out,
                "_tools added at this point: {}_\n",
                system
                    .tools_added
                    .iter()
                    .map(|tool| format!("`{}`", tool.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !system.tools_removed.is_empty() {
            let _ = writeln!(
                out,
                "_tools removed at this point: {}_\n",
                system
                    .tools_removed
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }
    if first {
        out.push_str("## System prompt\n\n_(none)_\n\n");
    }
}

fn render_tools(out: &mut String, tools: &[harness_api::ToolDescriptor]) {
    out.push_str("## Tools\n\n");
    if tools.is_empty() {
        out.push_str("No tool is available to the model.\n\n");
        return;
    }
    for tool in tools {
        let _ = writeln!(out, "### `{}` — {}\n", tool.name, tool.label);
        out.push_str(tool.description.trim());
        out.push_str("\n\n");
        let declaration = ToolDeclaration {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
        };
        out.push_str("Parameters:\n\n```json\n");
        out.push_str(
            &serde_json::to_string_pretty(&declaration.parameters)
                .unwrap_or_else(|_| "{}".to_string()),
        );
        out.push_str("\n```\n\n");
    }
}

fn render_transcript(out: &mut String, messages: &[Message]) {
    out.push_str("## Transcript\n\n");
    let mut users = 0;
    let mut assistants = 0;
    let mut results = 0;
    for message in messages {
        match message {
            Message::System(_) => {}
            Message::User(user) => {
                users += 1;
                let _ = writeln!(out, "### User #{users}\n");
                render_content(out, &user.content);
            }
            Message::Assistant(assistant) => {
                assistants += 1;
                if !assistant.content.is_empty() {
                    let _ = writeln!(
                        out,
                        "### Assistant #{assistants} ({:?})\n",
                        assistant.stop_reason
                    );
                    render_content(out, &assistant.content);
                }
            }
            Message::ToolResult(result) => {
                results += 1;
                let status = if result.is_error { "error" } else { "ok" };
                let _ = writeln!(
                    out,
                    "### Tool result #{results} — `{}` ({status})\n",
                    result.tool_name
                );
                render_content(out, &result.content);
            }
        }
    }
    if users == 0 && assistants == 0 && results == 0 {
        out.push_str("_(empty)_\n\n");
    }
}

fn render_content(out: &mut String, content: &[Content]) {
    for block in content {
        match block {
            Content::Text(text) => {
                out.push_str("```text\n");
                out.push_str(text.text.trim_end());
                out.push_str("\n```\n\n");
            }
            Content::Thinking(thinking) => {
                out.push_str("<details><summary>reasoning</summary>\n\n```text\n");
                out.push_str(thinking.thinking.trim_end());
                out.push_str("\n```\n\n</details>\n\n");
            }
            Content::ToolCall(call) => {
                let _ = writeln!(out, "**tool call** `{}`", call.name);
                if let Some(error) = &call.arguments_error {
                    let _ = writeln!(out, "\n_arguments could not be parsed: {error}_");
                }
                out.push_str("\n```json\n");
                out.push_str(
                    &serde_json::to_string_pretty(&call.arguments)
                        .unwrap_or_else(|_| "{}".to_string()),
                );
                out.push_str("\n```\n\n");
            }
            Content::Image(image) => {
                let _ = writeln!(out, "_(image: {})_\n", image.mime_type);
            }
        }
    }
}

fn render_usage(out: &mut String, snapshot: &AgentSnapshot) {
    out.push_str("## Usage\n\n");
    let usage = &snapshot.usage;
    let _ = writeln!(out, "- input: {}", usage.input);
    let _ = writeln!(out, "- output: {}", usage.output);
    // Totals fold away "nobody reported it", so the dump says so instead of
    // printing a zero the provider never sent.
    let _ = writeln!(
        out,
        "- cache read: {}",
        if usage.cache_read == 0 {
            "none reported".to_string()
        } else {
            usage.cache_read.to_string()
        }
    );
    let _ = writeln!(out, "- cache write: {}", usage.cache_write);
    let _ = writeln!(out, "- total: {}", usage.total_tokens);
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{
        AssistantMessage, Content, Message, StopReason, SystemMessage, TextContent,
        ThinkingContent, ToolCall, ToolResultMessage, UserMessage,
    };

    fn snapshot() -> AgentSnapshot {
        let mut snapshot = AgentSnapshot::empty();
        snapshot.messages = std::sync::Arc::new(vec![Message::System(SystemMessage {
            content: vec![TextContent::new("be brief")],
            sections: std::collections::BTreeMap::from([
                ("instructions".to_string(), "project rules".to_string()),
                ("skills".to_string(), "- `pdf`: read PDFs".to_string()),
            ]),
            tools_added: Vec::new(),
            tools_removed: Vec::new(),
            timestamp: 0,
        })]);
        snapshot.messages = std::sync::Arc::new(vec![
            snapshot.messages[0].clone(),
            Message::User(UserMessage::text("hello", 0)),
            Message::Assistant(AssistantMessage {
                content: vec![
                    Content::Thinking(ThinkingContent::new("hmm")),
                    Content::text("hi"),
                    Content::ToolCall(ToolCall {
                        id: "c1".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "echo hi"}),
                        arguments_error: None,
                    }),
                ],
                api: harness_api::ApiFormat::OpenAiChatCompletions,
                provider: harness_api::ProviderId::new("p"),
                model: "m".into(),
                response_model: None,
                response_id: None,
                thinking_level: harness_api::ThinkingLevel::Off,
                usage: harness_api::Usage::default(),
                stop_reason: StopReason::ToolUse,
                error_message: None,
                raw_stop_reason: None,
                timestamp: 0,
                duration_ms: Some(5),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                content: vec![Content::text("hi\n")],
                details: None,
                usage: None,
                is_error: false,
                duration_ms: Some(2),
                timestamp: 0,
            }),
        ]);
        snapshot
    }

    #[test]
    fn the_dump_names_the_prompt_sections_tools_and_transcript() {
        let markdown = request_markdown(&snapshot());
        assert!(markdown.starts_with("# Request\n"));
        assert!(markdown.contains("be brief"), "{markdown}");
        assert!(
            markdown.contains("### Section `instructions`"),
            "{markdown}"
        );
        assert!(markdown.contains("project rules"), "{markdown}");
        assert!(markdown.contains("### Section `skills`"), "{markdown}");
        assert!(markdown.contains("### User #1"), "{markdown}");
        assert!(markdown.contains("### Assistant #1"), "{markdown}");
        assert!(
            markdown.contains("### Tool result #1 — `bash` (ok)"),
            "{markdown}"
        );
        assert!(markdown.contains("\"command\": \"echo hi\""), "{markdown}");
        assert!(
            markdown.contains("<details><summary>reasoning</summary>"),
            "{markdown}"
        );
        assert!(
            markdown.contains("No tool is available"),
            "an empty loadout says so"
        );
    }

    #[test]
    fn the_dump_is_deterministic() {
        let snapshot = snapshot();
        assert_eq!(request_markdown(&snapshot), request_markdown(&snapshot));
    }

    #[test]
    fn an_absent_usage_value_is_labelled_instead_of_invented() {
        let markdown = request_markdown(&snapshot());
        assert!(
            markdown.contains("- cache read: none reported"),
            "{markdown}"
        );
        assert!(!markdown.contains("- cache read: 0"), "{markdown}");
    }
}
