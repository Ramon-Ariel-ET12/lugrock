//! Incremental assembly of the partial assistant message a provider streams.
//!
//! Every provider turns its own wire format into [`super::ProviderEvent`]s, but
//! the block bookkeeping around those events is the same for all of them: open a
//! block when the kind changes, accumulate deltas, close it with its
//! authoritative content, and salvage tool arguments that do not parse. That
//! work is protocol-independent, so it lives in the contract rather than in each
//! provider crate.
//!
//! [`PartialResponse`] is the accumulator. [`parse_tool_arguments`] is the
//! salvage rule it applies, exported for a decoder that assembles arguments
//! itself.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::content::{BlockKind, Content, TextContent, ThinkingContent, ToolCall};
use crate::api::message::{AssistantMessage, StopReason};
use crate::api::provider::ProviderEvent;
use crate::api::usage::Usage;

/// The error text used when a provider stream stops without a terminal event.
///
/// A response is only complete when the wire said so (a `[DONE]` sentinel, a
/// finish reason, `message_stop`). Both the provider decoders and the runtime's
/// own settlement path report the same sentence, so a truncated stream reads the
/// same however it was noticed.
pub const NOT_TERMINATED: &str = "provider stream ended without a terminal event";

/// Accumulates a response and emits the normalised block events.
///
/// Block boundaries follow the wire: a new block kind closes the previous one,
/// and `finish` closes whatever is still open. The partial message is shared by
/// `Arc`, so forwarding a delta costs one refcount bump.
pub struct PartialResponse {
    message: AssistantMessage,
    open: Option<OpenBlock>,
}

struct OpenBlock {
    index: u32,
    kind: BlockKind,
    buffer: String,
}

impl PartialResponse {
    /// Starts a response and returns the opener event.
    #[must_use]
    pub fn start(message: AssistantMessage) -> (Self, ProviderEvent) {
        let response = Self {
            message,
            open: None,
        };
        let event = ProviderEvent::Start {
            partial: response.snapshot(),
        };
        (response, event)
    }

    /// Current partial message.
    #[must_use]
    pub fn snapshot(&self) -> Arc<AssistantMessage> {
        Arc::new(self.message.clone())
    }

    /// Current usage snapshot.
    #[must_use]
    pub fn usage(&self) -> Usage {
        self.message.usage
    }

    /// Replaces the accumulated usage.
    pub fn set_usage(&mut self, usage: Usage) {
        self.message.usage = usage;
    }

    /// Appends reasoning text.
    pub fn thinking(&mut self, delta: &str) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        if self.open_kind() != Some(BlockKind::Thinking) {
            events.extend(self.close_block());
            events.extend(self.open_block(BlockKind::Thinking));
        }
        if delta.is_empty() {
            return events;
        }
        if let Some(open) = &mut self.open {
            open.buffer.push_str(delta);
            let index = open.index;
            let buffer = open.buffer.clone();
            if let Some(Content::Thinking(thinking)) = self.message.content.get_mut(index as usize)
            {
                thinking.thinking.clone_from(&buffer);
            }
            events.push(ProviderEvent::BlockDelta {
                index,
                kind: BlockKind::Thinking,
                delta: delta.to_string(),
                partial: self.snapshot(),
            });
        }
        events
    }

    /// Appends answer text.
    pub fn text(&mut self, delta: &str) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        if self.open_kind() != Some(BlockKind::Text) {
            events.extend(self.close_block());
            events.extend(self.open_block(BlockKind::Text));
        }
        if delta.is_empty() {
            return events;
        }
        if let Some(open) = &mut self.open {
            open.buffer.push_str(delta);
            let index = open.index;
            let buffer = open.buffer.clone();
            if let Some(Content::Text(text)) = self.message.content.get_mut(index as usize) {
                text.text.clone_from(&buffer);
            }
            events.push(ProviderEvent::BlockDelta {
                index,
                kind: BlockKind::Text,
                delta: delta.to_string(),
                partial: self.snapshot(),
            });
        }
        events
    }

    /// Appends a fragment of a tool call's argument JSON.
    pub fn tool_arguments(&mut self, id: &str, name: &str, delta: &str) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        if self.open_kind() != Some(BlockKind::ToolCall) {
            events.extend(self.close_block());
            events.extend(self.open_tool_block(id, name));
        }
        if delta.is_empty() {
            return events;
        }
        if let Some(open) = &mut self.open {
            open.buffer.push_str(delta);
            let index = open.index;
            events.push(ProviderEvent::BlockDelta {
                index,
                kind: BlockKind::ToolCall,
                delta: delta.to_string(),
                partial: self.snapshot(),
            });
        }
        events
    }

    /// Completes the open tool call, parsing its arguments.
    pub fn tool_call_end(&mut self, id: &str, name: &str) -> Vec<ProviderEvent> {
        let mut events = Vec::new();
        if self.open_kind() != Some(BlockKind::ToolCall) {
            events.extend(self.close_block());
            events.extend(self.open_tool_block(id, name));
        }
        let Some(open) = self.open.take() else {
            return events;
        };
        let (arguments, arguments_error) = parse_tool_arguments(&open.buffer);
        let tool_call = ToolCall {
            id: if id.is_empty() {
                format!("call_{}", open.index)
            } else {
                id.to_string()
            },
            name: name.to_string(),
            arguments,
            arguments_error,
        };
        if let Some(Content::ToolCall(slot)) = self.message.content.get_mut(open.index as usize) {
            *slot = tool_call.clone();
        }
        events.push(ProviderEvent::ToolCallEnd {
            index: open.index,
            tool_call,
            partial: self.snapshot(),
        });
        events
    }

    /// Closes the open block, if any.
    pub fn close(&mut self) -> Vec<ProviderEvent> {
        self.close_block()
    }

    /// Appends a complete tool call from accumulated argument text.
    pub fn add_tool_call(
        &mut self,
        id: &str,
        name: &str,
        raw_arguments: &str,
    ) -> Vec<ProviderEvent> {
        let mut events = self.close_block();
        let index = u32::try_from(self.message.content.len()).unwrap_or(u32::MAX);
        let (arguments, arguments_error) = parse_tool_arguments(raw_arguments);
        let tool_call = ToolCall {
            id: if id.is_empty() {
                format!("call_{index}")
            } else {
                id.to_string()
            },
            name: name.to_string(),
            arguments,
            arguments_error,
        };
        self.message
            .content
            .push(Content::ToolCall(tool_call.clone()));
        events.push(ProviderEvent::BlockStart {
            index,
            kind: BlockKind::ToolCall,
            partial: self.snapshot(),
        });
        events.push(ProviderEvent::ToolCallEnd {
            index,
            tool_call,
            partial: self.snapshot(),
        });
        events
    }

    /// Marks the response as failed, keeping what was streamed so far.
    pub fn fail(&mut self, message: &str) -> ProviderEvent {
        let _ = self.close_block();
        self.message.stop_reason = StopReason::Error;
        self.message.error_message = Some(message.to_string());
        ProviderEvent::Error {
            message: self.snapshot(),
        }
    }

    /// Finishes the response with a terminal event.
    pub fn finish(
        &mut self,
        usage: Usage,
        stop_reason: StopReason,
        raw_stop_reason: Option<String>,
    ) -> ProviderEvent {
        let _ = self.close_block();
        self.message.usage = usage;
        self.message.stop_reason = stop_reason;
        self.message.raw_stop_reason = raw_stop_reason;
        ProviderEvent::Done {
            message: self.snapshot(),
        }
    }

    /// Finishes the response as a failure, consuming it.
    #[must_use]
    pub fn finish_error(mut self, message: &str, aborted: bool) -> ProviderEvent {
        let _ = self.close_block();
        self.message.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        self.message.error_message = Some(message.to_string());
        ProviderEvent::Error {
            message: Arc::new(self.message),
        }
    }

    /// Finishes the response as a stream that never terminated.
    #[must_use]
    pub fn finish_unterminated(self) -> ProviderEvent {
        self.finish_error(NOT_TERMINATED, false)
    }

    /// The response so far, by value.
    #[must_use]
    pub fn into_message(self) -> AssistantMessage {
        self.message
    }

    fn open_kind(&self) -> Option<BlockKind> {
        self.open.as_ref().map(|open| open.kind)
    }

    fn open_block(&mut self, kind: BlockKind) -> Vec<ProviderEvent> {
        let index = u32::try_from(self.message.content.len()).unwrap_or(u32::MAX);
        self.message.content.push(match kind {
            BlockKind::Text => Content::Text(TextContent::default()),
            BlockKind::Thinking => Content::Thinking(ThinkingContent::default()),
            BlockKind::ToolCall => Content::ToolCall(ToolCall {
                id: String::new(),
                name: String::new(),
                arguments: json!({}),
                arguments_error: None,
            }),
        });
        self.open = Some(OpenBlock {
            index,
            kind,
            buffer: String::new(),
        });
        vec![ProviderEvent::BlockStart {
            index,
            kind,
            partial: self.snapshot(),
        }]
    }

    fn open_tool_block(&mut self, id: &str, name: &str) -> Vec<ProviderEvent> {
        let events = self.open_block(BlockKind::ToolCall);
        if let Some(open) = &self.open
            && let Some(Content::ToolCall(slot)) = self.message.content.get_mut(open.index as usize)
        {
            slot.id = id.to_string();
            slot.name = name.to_string();
        }
        events
    }

    fn close_block(&mut self) -> Vec<ProviderEvent> {
        let Some(open) = &self.open else {
            return Vec::new();
        };
        if open.kind == BlockKind::ToolCall {
            // A tool block stays open until `tool_call_end`: closing it here
            // would discard the accumulated argument text.
            return Vec::new();
        }
        let open = self.open.take().expect("checked above");
        vec![ProviderEvent::BlockEnd {
            index: open.index,
            kind: open.kind,
            content: open.buffer,
            partial: self.snapshot(),
        }]
    }
}

/// Parses accumulated argument JSON, mirroring Pi's salvage behaviour.
///
/// An empty fragment is an empty object. A payload that is valid JSON but not an
/// object, or that does not parse at all, becomes `{}` with the reason in the
/// error slot, so a malformed call is reported to the model instead of being
/// dropped or retried.
#[must_use]
pub fn parse_tool_arguments(raw: &str) -> (Value, Option<String>) {
    if raw.trim().is_empty() {
        return (json!({}), None);
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if value.is_object() => (value, None),
        Ok(_) => (
            json!({}),
            Some("tool arguments must be a JSON object".to_string()),
        ),
        Err(error) => (
            json!({}),
            Some(format!(
                "could not parse tool arguments: {error}; received: {raw}"
            )),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ids::ProviderId;
    use crate::api::model::ApiFormat;
    use crate::api::thinking::ThinkingLevel;

    fn response() -> (PartialResponse, ProviderEvent) {
        PartialResponse::start(AssistantMessage::pending(
            ApiFormat::OpenAiChatCompletions,
            ProviderId::new("test-provider"),
            "test",
            ThinkingLevel::Off,
        ))
    }

    #[test]
    fn text_opens_a_block_and_streams_deltas() {
        let (mut partial, start) = response();
        assert!(matches!(start, ProviderEvent::Start { .. }));

        let events = partial.text("he");
        assert!(matches!(events[0], ProviderEvent::BlockStart { .. }));
        assert!(matches!(events[1], ProviderEvent::BlockDelta { .. }));

        let events = partial.text("llo");
        assert_eq!(events.len(), 1, "the block stays open");
        let closed = partial.close();
        assert!(matches!(
            &closed[0],
            ProviderEvent::BlockEnd { content, .. } if content == "hello"
        ));
        assert_eq!(
            partial.snapshot().text_content(),
            "hello",
            "the partial carries the accumulated text"
        );
    }

    #[test]
    fn switching_block_kind_closes_the_previous_block() {
        let (mut partial, _) = response();
        partial.thinking("hmm");
        let events = partial.text("answer");
        assert!(matches!(events[0], ProviderEvent::BlockEnd { .. }));
        assert!(matches!(events[1], ProviderEvent::BlockStart { .. }));
    }

    #[test]
    fn tool_arguments_accumulate_and_parse() {
        let (mut partial, _) = response();
        partial.tool_arguments("call-1", "echo", "{\"value\":");
        let events = partial.tool_arguments("call-1", "echo", "\"x\"}");
        assert_eq!(events.len(), 1);
        let events = partial.tool_call_end("call-1", "echo");
        match &events[0] {
            ProviderEvent::ToolCallEnd { tool_call, .. } => {
                assert_eq!(tool_call.id, "call-1");
                assert_eq!(tool_call.name, "echo");
                assert_eq!(tool_call.arguments, json!({"value": "x"}));
            }
            other => panic!("expected a tool call end, got {other}"),
        }
    }

    #[test]
    fn invalid_arguments_are_reported_not_dropped() {
        let (mut partial, _) = response();
        partial.tool_arguments("call-1", "echo", "{\"value\":");
        let events = partial.tool_call_end("call-1", "echo");
        match &events[0] {
            ProviderEvent::ToolCallEnd { tool_call, .. } => {
                assert!(tool_call.arguments_error.is_some());
                assert_eq!(tool_call.arguments, json!({}));
            }
            other => panic!("expected a tool call end, got {other}"),
        }
    }

    #[test]
    fn finish_carries_usage_and_stop_reason() {
        let (mut partial, _) = response();
        partial.text("done");
        let event = partial.finish(
            Usage::new(1, 2, 3),
            StopReason::Stop,
            Some("stop".to_string()),
        );
        match event {
            ProviderEvent::Done { message } => {
                assert_eq!(message.text_content(), "done");
                assert_eq!(message.usage.total_tokens, 3);
                assert_eq!(message.stop_reason, StopReason::Stop);
            }
            other => panic!("expected done, got {other}"),
        }
    }

    #[test]
    fn an_unterminated_stream_keeps_what_was_streamed() {
        let (mut partial, _) = response();
        partial.text("half an answer");
        match partial.finish_unterminated() {
            ProviderEvent::Error { message } => {
                assert_eq!(message.text_content(), "half an answer");
                assert_eq!(message.stop_reason, StopReason::Error);
                assert_eq!(message.error_message.as_deref(), Some(NOT_TERMINATED));
            }
            other => panic!("expected an error, got {other}"),
        }
    }

    #[test]
    fn arguments_that_are_not_an_object_are_refused() {
        let (arguments, error) = parse_tool_arguments("[1, 2]");
        assert_eq!(arguments, json!({}));
        assert!(error.expect("refused").contains("JSON object"));
        let (arguments, error) = parse_tool_arguments("   ");
        assert_eq!(arguments, json!({}));
        assert!(error.is_none());
    }
}
