//! The compaction engine: which part of a transcript to replace with a summary,
//! how to ask for that summary, and how to validate the answer.
//!
//! The engine is deliberately free of I/O: it plans and builds requests. The
//! runtime performs the summarization call and commits the checkpoint, so a
//! frontend never sees provider plumbing and the core never learns a wire format.

use std::fmt::Write as _;

use harness_api::{
    CompactionCheckpoint, CompactionConfig, CompletionRequest, Message, ModelInfo, SUMMARY_CLOSE,
    SUMMARY_OPEN, ThinkingLevel, estimate_tokens, input_limit, message_tokens,
};

/// The excerpt cap of one message inside a summarization request, in characters.
///
/// Huge tool outputs are the bulk of a long transcript; the summary only needs
/// to know what they meant, so each message is clipped with a marker.
pub const EXCERPT_CHARS: usize = 4_000;

/// The minimum summary length accepted as a real summary.
pub const MIN_SUMMARY_CHARS: usize = 40;

/// The output budget requested for the summarizer.
pub const SUMMARY_OUTPUT_TOKENS: u32 = 1_024;

/// What a compaction is about to do.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionPlan {
    /// Index of the first message sent verbatim; everything after the system
    /// message and before it is covered by the new summary.
    pub keep_from: usize,
    /// Messages covered by the new summary, after the system message.
    pub covered_messages: usize,
    /// Messages after the system message that the previous checkpoint covered.
    pub previously_covered: usize,
    /// Messages the new summary adds on top of the previous one.
    pub newly_covered: usize,
    /// Request tokens the transcript needs right now, by estimate.
    pub tokens_before: u64,
}

/// Plans a compaction, or explains why there is nothing to do.
///
/// The plan never splits a tool call from its result: a cut point is only valid
/// when the first kept message is not a tool result and the last covered message
/// is not an assistant message with unanswered tool calls.
#[must_use]
pub fn plan(
    config: &CompactionConfig,
    model: &ModelInfo,
    messages: &[Message],
    previous: Option<&CompactionCheckpoint>,
) -> Option<CompactionPlan> {
    if messages.len() < 3 {
        return None;
    }
    let previously_covered = previous
        .map_or(0, |checkpoint| checkpoint.covered_messages)
        .min(messages.len().saturating_sub(1));
    let first_candidate = 1 + previously_covered;
    // Everything after the system message must be more than the recent tail that
    // stays verbatim, or there is nothing to summarize.
    if first_candidate >= messages.len()
        || messages.len().saturating_sub(1) <= config.min_recent_messages
    {
        return None;
    }

    let total = estimate_tokens(messages, &[]);
    let keep_target = match input_limit(model, config) {
        Some(limit) => {
            let share = u64::from(config.keep_recent_percent).min(90);
            limit.saturating_mul(share) / 100
        }
        // Without a published window the ratio is applied to what is there, so a
        // manual compaction still keeps a proportional recent tail.
        None => total.saturating_mul(u64::from(config.keep_recent_percent)) / 100,
    };

    // Walk back from the end until the kept tail is big enough, then widen it so
    // at least the configured minimum number of messages stays verbatim.
    let mut keep_from = messages.len();
    let mut kept_tokens = 0;
    while keep_from > 1 {
        let kept = messages.len() - keep_from;
        if kept >= config.min_recent_messages && kept_tokens >= keep_target {
            break;
        }
        keep_from -= 1;
        kept_tokens += message_tokens(&messages[keep_from]);
    }
    // Keep at least the configured recent messages; the percentage target only
    // decides how much more than that is kept.
    let floor = messages
        .len()
        .saturating_sub(config.min_recent_messages)
        .max(first_candidate + 1);
    keep_from = keep_from.min(floor).max(first_candidate + 1);
    while keep_from > first_candidate + 1 && !is_safe_cut(messages, keep_from) {
        keep_from -= 1;
    }
    // A cut at the first candidate means nothing new would be covered.
    if keep_from <= first_candidate || keep_from >= messages.len() {
        return None;
    }

    let covered_messages = keep_from - 1;
    Some(CompactionPlan {
        keep_from,
        covered_messages,
        previously_covered,
        newly_covered: covered_messages - previously_covered,
        tokens_before: total,
    })
}

/// Whether messages may be split at `index`.
#[must_use]
pub fn is_safe_cut(messages: &[Message], index: usize) -> bool {
    if index == 0 || index >= messages.len() {
        return false;
    }
    if matches!(messages[index], Message::ToolResult(_)) {
        return false;
    }
    if let Message::Assistant(assistant) = &messages[index - 1] {
        return assistant.tool_calls().is_empty();
    }
    true
}

/// The instructions the summarizer runs under.
///
/// The sections are fixed so a resumed model gets the same shape every time, and
/// so a missing section is visible instead of silently absent.
pub const SUMMARY_INSTRUCTIONS: &str = "\
You compact a coding-agent conversation so another model can continue the same \
work with less context. You are not talking to the user: output only the summary, \
with no preamble, no apology, and no offer to help.

Write these sections, in this order, omitting a section only when it is genuinely \
empty:

## Objective
What the user is trying to achieve, in their own terms.

## Requirements and constraints
Explicit requirements, constraints, preferences and prohibitions. Quote short \
requirements verbatim where the wording matters.

## Decisions
Technical decisions taken, each with its reason. Keep uncertainty uncertain: write \
\"unresolved\" rather than inventing a conclusion.

## Work completed
What was done, with the outcome (files changed, commands run, results seen).

## Current state
Where the work stands right now, including what is verified and what is not.

## Open tasks
Unfinished work, in the order it should continue.

## Blockers and open questions
Anything unresolved, failing, or waiting on the user.

## Files and locations
Paths, modules and functions that matter, exactly as written in the conversation.

## Commands, configuration and identifiers
Commands, flags, environment variables, model ids, ids and configuration values \
that must not be retyped from memory.

## Test results
Tests and checks that ran, and what they reported, including failures.

## Next steps
The immediate next actions.

Rules:
- Preserve exact paths, identifiers, code snippets, configuration values and error \
messages when they matter; never paraphrase them into something plausible.
- Keep tool outcomes as outcomes: what a command proved, not its full output.
- Do not invent decisions, files, results or user statements.
- Keep the summary dense; drop repetition and chit-chat.
- The recent messages after this excerpt are kept verbatim and are not repeated here.";

/// Builds the summarization request for a plan.
#[must_use]
pub fn summary_request(
    _config: &CompactionConfig,
    model: &ModelInfo,
    messages: &[Message],
    plan: &CompactionPlan,
    previous: Option<&CompactionCheckpoint>,
    focus: Option<&str>,
    session_id: Option<String>,
) -> CompletionRequest {
    let mut body = String::new();
    if let Some(previous) = previous {
        body.push_str("Existing summary of the part already covered:\n");
        body.push_str(SUMMARY_OPEN);
        body.push('\n');
        body.push_str(previous.summary.trim());
        body.push('\n');
        body.push_str(SUMMARY_CLOSE);
        body.push_str(
            "\n\nConversation since that summary, which the new summary must also cover:\n",
        );
    } else {
        body.push_str("Conversation to summarize:\n");
    }
    let start = 1 + plan.previously_covered;
    for message in &messages[start..plan.keep_from] {
        body.push_str(&excerpt(message));
    }
    if let Some(focus) = focus.map(str::trim).filter(|focus| !focus.is_empty()) {
        body.push_str("\nFocus requested by the user for this compaction: ");
        body.push_str(focus);
        body.push_str(
            "\nHonour it while keeping every requirement, constraint and unresolved \
             question above; do not drop unrelated critical context to make room for it.\n",
        );
    }
    let max_output = model
        .max_output_tokens
        .map_or(SUMMARY_OUTPUT_TOKENS, |tokens| {
            u32::try_from(tokens.min(u64::from(SUMMARY_OUTPUT_TOKENS)))
                .unwrap_or(SUMMARY_OUTPUT_TOKENS)
        })
        .max(512);
    CompletionRequest {
        model: model.clone(),
        messages: vec![
            Message::System(harness_api::SystemMessage::text(
                SUMMARY_INSTRUCTIONS,
                harness_api::now_millis(),
            )),
            Message::User(harness_api::UserMessage::text(
                body,
                harness_api::now_millis(),
            )),
        ],
        tools: Vec::new(),
        thinking_level: ThinkingLevel::Off,
        max_output_tokens: Some(max_output),
        session_id,
    }
}

/// One message rendered for the summarizer, clipped to [`EXCERPT_CHARS`].
#[must_use]
pub fn excerpt(message: &Message) -> String {
    let mut line = String::new();
    match message {
        Message::System(system) => {
            line.push_str("[system] ");
            for content in &system.content {
                line.push_str(content.text.trim());
                line.push(' ');
            }
            for (name, text) in &system.sections {
                line.push_str(name);
                line.push_str(": ");
                line.push_str(text.trim());
                line.push(' ');
            }
        }
        Message::User(user) => {
            line.push_str("[user] ");
            for content in &user.content {
                if let Some(text) = content.as_text() {
                    line.push_str(text);
                } else if matches!(content, harness_api::Content::Image(_)) {
                    line.push_str("[image]");
                }
            }
        }
        Message::Assistant(assistant) => {
            line.push_str("[assistant] ");
            let thinking = assistant.thinking_content();
            if !thinking.trim().is_empty() {
                line.push_str("(reasoning) ");
                line.push_str(&thinking);
                line.push(' ');
            }
            line.push_str(&assistant.text_content());
            for call in assistant.tool_calls() {
                let _ = write!(
                    line,
                    " [tool_call {} {}]",
                    call.name,
                    clip(&call.arguments.to_string(), 600)
                );
            }
            if let Some(error) = &assistant.error_message {
                let _ = write!(line, " [error] {error}");
            }
        }
        Message::ToolResult(result) => {
            line.push_str("[tool_result ");
            line.push_str(&result.tool_name);
            if result.is_error {
                line.push_str(" (failed)");
            }
            line.push_str("] ");
            for content in &result.content {
                if let Some(text) = content.as_text() {
                    line.push_str(text);
                }
            }
        }
    }
    line.push('\n');
    clip(&line, EXCERPT_CHARS)
}

/// Clips a string to `limit` characters, marking the cut.
#[must_use]
pub fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(limit).collect();
    clipped.push_str("\n… (clipped)");
    clipped
}

/// Validates and normalizes a summary the provider produced.
///
/// A fenced answer is unwrapped; a summary that is too short is refused; one that
/// is too long is cut at the configured cap and marked, because the alternative
/// (replacing a working context with nothing) is worse than a shorter summary.
pub fn validate_summary(
    config: &CompactionConfig,
    raw: &str,
) -> Result<String, harness_api::CompactionError> {
    let mut text = raw.trim().to_string();
    if let Some(rest) = text.strip_prefix("```") {
        let rest = rest.split_once('\n').map_or(rest, |(_, body)| body);
        text = rest
            .trim_end()
            .trim_end_matches("```")
            .trim_end()
            .to_string();
    }
    if text.chars().count() < MIN_SUMMARY_CHARS {
        return Err(harness_api::CompactionError::EmptySummary);
    }
    let limit = config.max_summary_chars;
    if text.chars().count() > limit {
        text = clip(&text, limit);
    }
    Ok(text)
}

/// Counts the sections a summary actually contains, for diagnostics and tests.
#[must_use]
pub fn section_count(summary: &str) -> usize {
    summary
        .lines()
        .filter(|line| line.starts_with("## ") && line.len() > 3)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{Message, ModelId, ModelInfo, UserMessage};

    fn user(text: &str) -> Message {
        Message::User(UserMessage::text(text, 0))
    }

    fn model(window: u64) -> ModelInfo {
        ModelInfo {
            id: ModelId::new("mock", "m"),
            display_name: "Mock".into(),
            api_format: harness_api::ApiFormat::OpenAiChatCompletions,
            context_window: window,
            max_output_tokens: Some(256),
            supports_reasoning: false,
            supported_modalities: Vec::new(),
            pricing: None,
            cost_class: harness_api::CostClass::Unknown,
            base_url: None,
            ..ModelInfo::default()
        }
    }

    fn transcript(turns: usize) -> Vec<Message> {
        let mut messages = vec![Message::System(harness_api::SystemMessage::text(
            "system prompt",
            0,
        ))];
        for index in 0..turns {
            messages.push(user(&format!("question {index} {}", "x".repeat(200))));
            messages.push(Message::Assistant(harness_api::AssistantMessage {
                content: vec![harness_api::Content::text(format!("answer {index}"))],
                ..harness_api::AssistantMessage::pending(
                    harness_api::ApiFormat::OpenAiChatCompletions,
                    "mock".into(),
                    "m",
                    ThinkingLevel::Off,
                )
            }));
        }
        messages
    }

    #[test]
    fn a_system_message_alone_has_nothing_to_compact() {
        let config = CompactionConfig::default();
        assert!(plan(&config, &model(1_000), &transcript(0), None).is_none());
        // One exchange can be compacted: the user message is covered and the
        // answer stays verbatim.
        let one = plan(&config, &model(1_000), &transcript(1), None).expect("a plan");
        assert_eq!(one.covered_messages, 1);
        // A minimum tail longer than the conversation refuses.
        let strict = CompactionConfig {
            min_recent_messages: 10,
            ..CompactionConfig::default()
        };
        assert!(plan(&strict, &model(1_000), &transcript(1), None).is_none());
    }

    #[test]
    fn a_long_conversation_keeps_a_recent_tail_and_covers_the_rest() {
        let config = CompactionConfig::default();
        let messages = transcript(40);
        let first = plan(&config, &model(1_000), &messages, None).expect("a plan");
        assert!(first.keep_from > 1);
        assert!(first.keep_from < messages.len());
        assert_eq!(first.covered_messages, first.keep_from - 1);
        assert_eq!(first.newly_covered, first.covered_messages);
        assert!(messages.len() - first.keep_from >= config.min_recent_messages);
        assert!(is_safe_cut(&messages, first.keep_from));
    }

    #[test]
    fn a_cut_never_separates_a_tool_call_from_its_result() {
        let config = CompactionConfig::default();
        let mut messages = transcript(20);
        // Replace the tail with assistant tool call + result pairs.
        let call = harness_api::Content::ToolCall(harness_api::ToolCall {
            id: "call-1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
            arguments_error: None,
        });
        messages.push(Message::Assistant(harness_api::AssistantMessage {
            content: vec![call],
            stop_reason: harness_api::StopReason::ToolUse,
            ..harness_api::AssistantMessage::pending(
                harness_api::ApiFormat::OpenAiChatCompletions,
                "mock".into(),
                "m",
                ThinkingLevel::Off,
            )
        }));
        messages.push(Message::ToolResult(harness_api::ToolResultMessage {
            tool_call_id: "call-1".into(),
            tool_name: "bash".into(),
            content: vec![harness_api::Content::text("listing")],
            details: None,
            usage: None,
            is_error: false,
            duration_ms: None,
            timestamp: 0,
        }));
        let first = plan(&config, &model(1_000), &messages, None).expect("a plan");
        assert!(is_safe_cut(&messages, first.keep_from));
        assert!(!matches!(messages[first.keep_from], Message::ToolResult(_)));
        assert!(matches!(
            messages[first.keep_from - 1],
            Message::Assistant(_) | Message::User(_)
        ));
    }

    #[test]
    fn a_second_compaction_builds_on_the_first() {
        let config = CompactionConfig::default();
        let messages = transcript(40);
        let first = plan(&config, &model(1_000), &messages, None).expect("first");
        let checkpoint = CompactionCheckpoint {
            generation: 1,
            summary: "first summary".into(),
            covered_messages: first.covered_messages,
            created_at: 0,
            model: None,
            tokens_before: None,
            tokens_after: None,
            estimated: true,
            focus: None,
        };
        let longer = transcript(60);
        let second = plan(&config, &model(1_000), &longer, Some(&checkpoint)).expect("second");
        assert_eq!(second.previously_covered, first.covered_messages);
        assert!(second.covered_messages > first.covered_messages);
        assert_eq!(
            second.newly_covered,
            second.covered_messages - first.covered_messages
        );

        let request = summary_request(
            &config,
            &model(1_000),
            &longer,
            &second,
            Some(&checkpoint),
            Some("keep the API notes"),
            None,
        );
        let body = request.messages[1]
            .as_user()
            .and_then(|user| user.content.iter().find_map(|content| content.as_text()))
            .expect("user body");
        assert!(body.contains("Existing summary"));
        assert!(body.contains("first summary"));
        assert!(body.contains("keep the API notes"));
    }

    #[test]
    fn the_request_has_no_tools_and_a_bounded_output() {
        let config = CompactionConfig::default();
        let messages = transcript(40);
        let planned = plan(&config, &model(1_000), &messages, None).expect("plan");
        let request = summary_request(
            &config,
            &model(1_000),
            &messages,
            &planned,
            None,
            None,
            None,
        );
        assert!(request.tools.is_empty());
        assert_eq!(request.thinking_level, ThinkingLevel::Off);
        assert!(
            request
                .max_output_tokens
                .is_some_and(|tokens| tokens >= 512)
        );
    }

    #[test]
    fn a_huge_tool_output_is_clipped_not_copied() {
        let message = Message::ToolResult(harness_api::ToolResultMessage {
            tool_call_id: "c".into(),
            tool_name: "bash".into(),
            content: vec![harness_api::Content::text("y".repeat(50_000))],
            details: None,
            usage: None,
            is_error: false,
            duration_ms: None,
            timestamp: 0,
        });
        let line = excerpt(&message);
        assert!(line.chars().count() <= EXCERPT_CHARS + 32);
        assert!(line.contains("clipped"));
    }

    #[test]
    fn short_and_fenced_summaries_are_handled() {
        let config = CompactionConfig::default();
        assert!(validate_summary(&config, "too short").is_err());
        let fenced = format!(
            "```\n{}\n```",
            "## Objective\n".to_string() + &"detail ".repeat(20)
        );
        let summary = validate_summary(&config, &fenced).expect("valid");
        assert!(summary.starts_with("## Objective"));
        assert!(!summary.contains("```"));
        assert_eq!(section_count(&summary), 1);
    }

    #[test]
    fn an_over_long_summary_is_cut_and_marked() {
        let config = CompactionConfig {
            max_summary_chars: 1_000,
            ..CompactionConfig::default()
        };
        let summary = validate_summary(&config, &"a".repeat(5_000)).expect("valid");
        assert!(summary.chars().count() <= 1_000 + 32);
        assert!(summary.contains("clipped"));
    }

    #[test]
    fn a_model_without_a_window_still_gets_a_ratio_of_the_transcript() {
        let config = CompactionConfig::default();
        let messages = transcript(40);
        let planned = plan(&config, &model(0), &messages, None).expect("plan");
        assert!(planned.keep_from > 1 && planned.keep_from < messages.len());
    }
}
