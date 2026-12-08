//! Message content blocks, mirroring Pi's `TextContent`/`ThinkingContent`/`ImageContent`/`ToolCall`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Plain text produced by the user or the model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TextContent {
    /// The text itself.
    pub text: String,
}

impl TextContent {
    /// Creates a text block.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

impl From<&str> for TextContent {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// Reasoning output from a reasoning-capable model.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ThinkingContent {
    /// The reasoning text.
    pub thinking: String,
    /// True when the provider redacted the reasoning and only kept a signature.
    #[serde(default)]
    pub redacted: bool,
}

impl ThinkingContent {
    /// Creates a thinking block.
    #[must_use]
    pub fn new(thinking: impl Into<String>) -> Self {
        Self {
            thinking: thinking.into(),
            redacted: false,
        }
    }
}

/// Base64-encoded image content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageContent {
    /// Base64 payload without a data-URL prefix.
    pub data: String,
    /// MIME type, for example `image/png`.
    pub mime_type: String,
}

/// A tool invocation emitted by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned call id, echoed on the tool result.
    pub id: String,
    /// Name of the tool the model asked for.
    pub name: String,
    /// Parsed arguments. `{}` when `arguments_error` is set.
    pub arguments: Value,
    /// Set when the streamed argument text was not a valid JSON object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

impl ToolCall {
    /// Creates a tool call with parsed arguments.
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            arguments_error: None,
        }
    }
}

/// One block of message content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    /// Plain text.
    Text(TextContent),
    /// Reasoning text.
    Thinking(ThinkingContent),
    /// Image (user input only).
    Image(ImageContent),
    /// Tool call (assistant output only).
    ToolCall(ToolCall),
}

impl Content {
    /// Creates a text block.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextContent::new(text))
    }

    /// Returns the text of a text block.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(t) => Some(&t.text),
            _ => None,
        }
    }

    /// Returns the tool call of a tool-call block.
    #[must_use]
    pub fn as_tool_call(&self) -> Option<&ToolCall> {
        match self {
            Self::ToolCall(c) => Some(c),
            _ => None,
        }
    }

    /// Returns the reasoning text of a thinking block.
    #[must_use]
    pub fn as_thinking(&self) -> Option<&str> {
        match self {
            Self::Thinking(t) => Some(&t.thinking),
            _ => None,
        }
    }
}

/// Kind of a streaming content block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    /// Text block.
    Text,
    /// Reasoning block.
    Thinking,
    /// Tool call block.
    ToolCall,
}
