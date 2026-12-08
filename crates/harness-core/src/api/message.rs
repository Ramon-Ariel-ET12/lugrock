//! The transcript: system, user, assistant and tool-result messages.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::content::{Content, TextContent, ToolCall};
use crate::api::ids::ProviderId;
use crate::api::model::ApiFormat;
use crate::api::thinking::ThinkingLevel;
use crate::api::tools::ToolDeclaration;
use crate::api::usage::Usage;

/// Why an assistant message ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// Stream still running.
    Pending,
    /// Natural end of turn.
    Stop,
    /// Output token limit reached; tool arguments may be truncated.
    Length,
    /// The model asked for tool calls.
    ToolUse,
    /// The request failed.
    Error,
    /// The run was aborted.
    Aborted,
}

/// Instructions and tool declarations at one point in the transcript.
///
/// The leading system message carries the base prompt and the complete tool
/// declarations. Later system messages add instructions or patch the tool set,
/// so replaying every system message in order yields the current prompt and the
/// tool loadout the model was told about.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemMessage {
    /// Instruction text.
    pub content: Vec<TextContent>,
    /// Named prompt sections; a later message replaces or removes one by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sections: BTreeMap<String, String>,
    /// Complete tool definitions that become available at this point.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools_added: Vec<ToolDeclaration>,
    /// Tool names that stop being available at this point.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools_removed: Vec<String>,
    /// Creation time.
    pub timestamp: super::Timestamp,
}

impl SystemMessage {
    /// Creates a system message carrying only text.
    #[must_use]
    pub fn text(text: impl Into<String>, timestamp: super::Timestamp) -> Self {
        Self {
            content: vec![TextContent::new(text)],
            sections: BTreeMap::new(),
            tools_added: Vec::new(),
            tools_removed: Vec::new(),
            timestamp,
        }
    }

    /// The instruction text, lines joined by newlines.
    #[must_use]
    pub fn text_content(&self) -> String {
        self.content
            .iter()
            .map(|t| t.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A message from the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    /// Text and images.
    pub content: Vec<Content>,
    /// Creation time.
    pub timestamp: super::Timestamp,
}

impl UserMessage {
    /// Creates a text-only user message.
    #[must_use]
    pub fn text(text: impl Into<String>, timestamp: super::Timestamp) -> Self {
        Self {
            content: vec![Content::text(text)],
            timestamp,
        }
    }
}

/// A message produced by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    /// Text, thinking and tool-call blocks in emission order.
    pub content: Vec<Content>,
    /// Wire format that produced the message.
    pub api: ApiFormat,
    /// Provider id.
    pub provider: ProviderId,
    /// Model id that was requested.
    pub model: String,
    /// Model id the provider reported back, when it differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// Provider response id, for diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Thinking level the agent requested for this response.
    pub thinking_level: ThinkingLevel,
    /// Token usage.
    pub usage: Usage,
    /// Why the message ended.
    pub stop_reason: StopReason,
    /// Failure text for `Error`/`Aborted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Provider's own stop reason string, kept for debugging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_stop_reason: Option<String>,
    /// Request start time.
    pub timestamp: super::Timestamp,
    /// Time to completion, measured by the provider extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

impl AssistantMessage {
    /// Builds a message skeleton for a request that has not produced output yet.
    #[must_use]
    pub fn pending(
        api: ApiFormat,
        provider: ProviderId,
        model: impl Into<String>,
        thinking_level: ThinkingLevel,
    ) -> Self {
        Self {
            content: Vec::new(),
            api,
            provider,
            model: model.into(),
            response_model: None,
            response_id: None,
            thinking_level,
            usage: Usage::default(),
            stop_reason: StopReason::Pending,
            error_message: None,
            raw_stop_reason: None,
            timestamp: super::now_millis(),
            duration_ms: None,
        }
    }

    /// The concatenated text blocks.
    #[must_use]
    pub fn text_content(&self) -> String {
        self.content
            .iter()
            .filter_map(Content::as_text)
            .collect::<Vec<_>>()
            .join("")
    }

    /// The concatenated reasoning blocks.
    #[must_use]
    pub fn thinking_content(&self) -> String {
        self.content
            .iter()
            .filter_map(Content::as_thinking)
            .collect::<Vec<_>>()
            .join("")
    }

    /// Every tool call in the message, in order.
    #[must_use]
    pub fn tool_calls(&self) -> Vec<&ToolCall> {
        self.content
            .iter()
            .filter_map(Content::as_tool_call)
            .collect()
    }

    /// True when the message ended in failure.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        matches!(self.stop_reason, StopReason::Error | StopReason::Aborted)
    }
}

/// The result of one tool call, as the model sees it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResultMessage {
    /// Call this result answers.
    pub tool_call_id: String,
    /// Tool that produced it.
    pub tool_name: String,
    /// Text and image content returned to the model.
    pub content: Vec<Content>,
    /// Structured details, not sent to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    /// Usage of the tool itself, when it called a model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Whether the result reports failure.
    pub is_error: bool,
    /// Execution duration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Creation time.
    pub timestamp: super::Timestamp,
}

/// One entry in the conversation transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    /// Instructions and tool declarations.
    System(SystemMessage),
    /// User input.
    User(UserMessage),
    /// Model output.
    Assistant(AssistantMessage),
    /// Tool result fed back to the model.
    ToolResult(ToolResultMessage),
}

impl Message {
    /// Role name (`system`, `user`, `assistant`, `tool_result`).
    #[must_use]
    pub fn role(&self) -> &'static str {
        match self {
            Self::System(_) => "system",
            Self::User(_) => "user",
            Self::Assistant(_) => "assistant",
            Self::ToolResult(_) => "toolResult",
        }
    }

    /// Borrows the assistant payload.
    #[must_use]
    pub fn as_assistant(&self) -> Option<&AssistantMessage> {
        match self {
            Self::Assistant(m) => Some(m),
            _ => None,
        }
    }

    /// Borrows the tool-result payload.
    #[must_use]
    pub fn as_tool_result(&self) -> Option<&ToolResultMessage> {
        match self {
            Self::ToolResult(m) => Some(m),
            _ => None,
        }
    }

    /// Borrows the user payload.
    #[must_use]
    pub fn as_user(&self) -> Option<&UserMessage> {
        match self {
            Self::User(m) => Some(m),
            _ => None,
        }
    }

    /// Timestamp of the underlying message.
    #[must_use]
    pub fn timestamp(&self) -> super::Timestamp {
        match self {
            Self::System(m) => m.timestamp,
            Self::User(m) => m.timestamp,
            Self::Assistant(m) => m.timestamp,
            Self::ToolResult(m) => m.timestamp,
        }
    }

    /// Creates a user text message.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::User(UserMessage::text(text, super::now_millis()))
    }
}

/// The effective named prompt sections across a transcript.
///
/// A later system message replaces a section of the same name, and an empty
/// value removes it, exactly as [`SystemMessage`] documents. The result is in
/// section-name order.
///
/// This is the rule every provider encoder has to apply, so it lives with the
/// contract instead of in each protocol: a tool-guidance section that the
/// runtime replaced stays one section, and a loadout that shrank stops being
/// announced.
#[must_use]
pub fn merged_sections(messages: &[Message]) -> Vec<String> {
    let mut sections: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for message in messages {
        if let Message::System(system) = message {
            for (name, value) in &system.sections {
                if value.trim().is_empty() {
                    sections.remove(name.as_str());
                } else {
                    sections.insert(name.as_str(), value.as_str());
                }
            }
        }
    }
    sections.into_values().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_merge_by_name_with_the_last_one_winning() {
        let mut first = SystemMessage::text("prompt", 0);
        first
            .sections
            .insert("tools".into(), "old tool guidance".into());
        first.sections.insert("style".into(), "terse".into());
        let mut second = SystemMessage::text("", 1);
        second
            .sections
            .insert("tools".into(), "new tool guidance".into());
        let messages = vec![
            Message::System(first),
            Message::user_text("go"),
            Message::System(second),
        ];

        let sections = merged_sections(&messages);
        assert_eq!(sections.len(), 2, "one copy per name");
        assert!(sections.contains(&"new tool guidance".to_string()));
        assert!(!sections.iter().any(|s| s.contains("old tool")));
        assert!(sections.contains(&"terse".to_string()));
    }

    #[test]
    fn an_empty_section_value_removes_the_section() {
        let mut first = SystemMessage::text("prompt", 0);
        first.sections.insert("tools".into(), "guidance".into());
        let mut second = SystemMessage::text("", 1);
        second.sections.insert("tools".into(), "   ".into());
        let messages = vec![Message::System(first), Message::System(second)];
        assert!(merged_sections(&messages).is_empty());
    }
}
