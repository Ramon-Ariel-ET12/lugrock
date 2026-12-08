//! Anthropic Messages: request body and SSE decoder.
//!
//! Command Code serves Claude models, and a few open models, on `/v1/messages`
//! only. The route is implemented and fixture-tested; the free models in the
//! live catalog advertise `/chat/completions` and `/responses`, so this path
//! has no live coverage by design (see docs/limitations.md).

use crate::api::{
    AssistantMessage, CompletionRequest, Content, Message, ModelCapability, ProviderStream,
    StopReason, Support, Usage,
};
use crate::providers::protocols::AnthropicUsage;
use crate::providers::protocols::wire::{Format, Pump};
use crate::providers::transport::{SseEvent, SseStream, field_str};
use serde_json::{Value, json};

/// Builds the request body.
#[must_use]
pub fn body(request: &CompletionRequest, stream: bool) -> Value {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut sections = crate::api::merged_sections(&request.messages);

    for message in &request.messages {
        match message {
            Message::System(system_message) => {
                let mut text = system_message.text_content();
                for section in sections.drain(..) {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&section);
                }
                if text.trim().is_empty() {
                    continue;
                }
                if system.is_empty() {
                    system = text;
                } else {
                    messages.push(json!({
                        "role": "user",
                        "content": [{"type": "text", "text": text}],
                    }));
                }
            }
            Message::User(user) => {
                let content = user
                    .content
                    .iter()
                    .filter_map(|content| match content {
                        Content::Text(text) => Some(json!({"type": "text", "text": text.text})),
                        Content::Image(image) => Some(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": image.mime_type,
                                "data": image.data,
                            },
                        })),
                        Content::Thinking(_) | Content::ToolCall(_) => None,
                    })
                    .collect::<Vec<_>>();
                messages.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant(assistant) => {
                let mut content = Vec::new();
                let text = assistant.text_content();
                if !text.is_empty() {
                    content.push(json!({"type": "text", "text": text}));
                }
                for call in assistant.tool_calls() {
                    content.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": call.arguments,
                    }));
                }
                if !content.is_empty() {
                    messages.push(json!({"role": "assistant", "content": content}));
                }
            }
            Message::ToolResult(result) => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|content| content.as_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                messages.push(json!({
                    "role": "user",
                    "content": [{
                        "type": "tool_result",
                        "tool_use_id": result.tool_call_id,
                        "content": text,
                        "is_error": result.is_error,
                    }],
                }));
            }
        }
    }

    let mut payload = json!({
        "model": request.model.id.model,
        "stream": stream,
        "max_tokens": request
            .max_output_tokens
            .or_else(|| request.model.max_output_tokens.and_then(|value| u32::try_from(value).ok()))
            .unwrap_or(8_192),
        "messages": messages,
    });
    apply_thinking(&mut payload, request);
    if !system.is_empty() {
        payload["system"] = json!(system);
    }
    if !request.tools.is_empty() {
        payload["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    })
                })
                .collect(),
        );
    }
    payload
}

/// Adds the thinking request when the user asked for a level.
///
/// Adaptive thinking is required by newer Claude models (Opus 4.6+, Sonnet 4.6/5,
/// Fable 5+); older models take the budget form. The rule mirrors the official
/// provider reference. A model that explicitly reports no reasoning support never
/// receives a thinking block; an unreported model does, because the user asked
/// for it by selecting the level.
fn apply_thinking(payload: &mut Value, request: &CompletionRequest) {
    if !request.thinking_level.is_enabled()
        || request.model.capability(ModelCapability::Reasoning) == Support::Unsupported
    {
        return;
    }
    let max_tokens = payload
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(8_192);
    if adaptive_thinking(&request.model.id.model) {
        payload["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        payload["output_config"] = json!({"effort": thinking_effort(request)});
        return;
    }
    // The budget must leave room for an answer and stay above the API minimum.
    if max_tokens <= 2_048 {
        return;
    }
    let budget = thinking_budget(request).min(max_tokens - 1_024).max(1_024);
    payload["thinking"] = json!({
        "type": "enabled",
        "budget_tokens": budget,
        "display": "summarized",
    });
}

/// Newer Claude models reject the budget form and require adaptive thinking.
fn adaptive_thinking(model: &str) -> bool {
    const MARKERS: &[&str] = &[
        "opus-4-6",
        "opus-4.6",
        "opus-4-7",
        "opus-4.7",
        "opus-4-8",
        "opus-4.8",
        "opus-5",
        "sonnet-4-6",
        "sonnet-4.6",
        "sonnet-5",
        "fable-5",
        "mythos-5",
    ];
    MARKERS.iter().any(|marker| model.contains(marker))
}

fn thinking_budget(request: &CompletionRequest) -> u64 {
    match request.thinking_level {
        crate::api::ThinkingLevel::Minimal => 1_024,
        crate::api::ThinkingLevel::Low => 2_048,
        crate::api::ThinkingLevel::Medium => 8_192,
        crate::api::ThinkingLevel::High
        | crate::api::ThinkingLevel::XHigh
        | crate::api::ThinkingLevel::Max => 16_384,
        crate::api::ThinkingLevel::Off => 0,
    }
}

fn thinking_effort(request: &CompletionRequest) -> &'static str {
    match request.thinking_level {
        crate::api::ThinkingLevel::Minimal
        | crate::api::ThinkingLevel::Low
        | crate::api::ThinkingLevel::Off => "low",
        crate::api::ThinkingLevel::Medium => "medium",
        crate::api::ThinkingLevel::High
        | crate::api::ThinkingLevel::XHigh
        | crate::api::ThinkingLevel::Max => "high",
    }
}

/// Decoding state: usage, the stop reason and the tool call in progress.
///
/// The response and its event queue belong to the shared driver; what stays here
/// is the Anthropic vocabulary. Its tool calls are streamed as block deltas and
/// completed by `content_block_stop`, so the identity of the open call is state
/// this decoder owns.
#[derive(Default)]
struct MessagesDecoder {
    usage: Usage,
    raw_stop: Option<String>,
    /// Identity of the tool call opened by `content_block_start`.
    open_tool: Option<(String, String)>,
}

/// Turns an Anthropic Messages SSE stream into normalised provider events.
#[must_use]
pub fn stream(events: SseStream, message: AssistantMessage) -> ProviderStream {
    crate::providers::protocols::wire::drive(events, message, MessagesDecoder::default())
}

impl Format for MessagesDecoder {
    fn frame(&mut self, pump: &mut Pump, event: &SseEvent) {
        let value = match event.json() {
            Ok(value) => value,
            // A payload that is not JSON is a broken stream, not a frame to skip:
            // reporting `NOT_TERMINATED` later would lose the offending payload.
            Err(error) => {
                pump.fail(&error.to_string());
                return;
            }
        };
        // The SSE name is authoritative; the payload repeats it as `type`.
        let kind = if event.event.is_empty() || event.event == "message" {
            field_str(&value, "type").unwrap_or_default().to_string()
        } else {
            event.event.clone()
        };
        match kind.as_str() {
            "message_start" => {
                if let Some(usage) = value
                    .get("message")
                    .and_then(|message| message.get("usage"))
                    && let Ok(parsed) = serde_json::from_value::<AnthropicUsage>(usage.clone())
                {
                    self.usage = parsed.merge_into(self.usage);
                }
            }
            "content_block_start" => {
                if let Some(block) = value.get("content_block") {
                    self.start_block(pump, block);
                }
            }
            "content_block_delta" => {
                if let Some(delta) = value.get("delta") {
                    self.apply_delta(pump, delta);
                }
            }
            "content_block_stop" => {
                if let Some((id, name)) = self.open_tool.take() {
                    let events = pump.partial().tool_call_end(&id, &name);
                    pump.emit(events);
                } else {
                    pump.close_blocks();
                }
            }
            "message_delta" => {
                if let Some(delta) = value.get("delta")
                    && let Some(reason) = field_str(delta, "stop_reason")
                {
                    self.raw_stop = Some(reason.to_string());
                }
                if let Some(usage) = value.get("usage")
                    && let Ok(parsed) = serde_json::from_value::<AnthropicUsage>(usage.clone())
                {
                    self.usage = parsed.merge_into(self.usage);
                }
            }
            "message_stop" => pump.mark_terminal(),
            "error" => {
                let message = value
                    .get("error")
                    .and_then(|error| field_str(error, "message"))
                    .unwrap_or("the message failed");
                pump.fail(message);
            }
            _ => {}
        }
    }

    fn close(&mut self, pump: &mut Pump) {
        // A tool call that never saw `content_block_stop` is completed here, so
        // its arguments are not silently dropped.
        if let Some((id, name)) = self.open_tool.take() {
            let events = pump.partial().tool_call_end(&id, &name);
            pump.emit(events);
        }
        pump.close_blocks();
    }

    fn usage(&self) -> Usage {
        self.usage
    }

    fn stop(&self) -> Option<StopReason> {
        Some(match self.raw_stop.as_deref() {
            Some("max_tokens") => StopReason::Length,
            Some("tool_use") => StopReason::ToolUse,
            // `end_turn`, `stop_sequence`, an unknown reason or no reason at all.
            Some(_) | None => StopReason::Stop,
        })
    }

    fn raw_stop(&self) -> Option<String> {
        self.raw_stop.clone()
    }
}

impl MessagesDecoder {
    fn start_block(&mut self, pump: &mut Pump, block: &Value) {
        let block_type = field_str(block, "type").unwrap_or_default();
        match block_type {
            "text" => {
                if let Some(text) = field_str(block, "text")
                    && !text.is_empty()
                {
                    let events = pump.partial().text(text);
                    pump.emit(events);
                }
            }
            "thinking" => {
                if let Some(thinking) = field_str(block, "thinking")
                    && !thinking.is_empty()
                {
                    let events = pump.partial().thinking(thinking);
                    pump.emit(events);
                }
            }
            "tool_use" => {
                // The call is announced here and completed on the next
                // `content_block_stop`; keep its identity for that event.
                self.open_tool = Some((
                    field_str(block, "id").unwrap_or_default().to_string(),
                    field_str(block, "name").unwrap_or_default().to_string(),
                ));
            }
            _ => {}
        }
    }

    fn apply_delta(&mut self, pump: &mut Pump, delta: &Value) {
        let delta_type = field_str(delta, "type").unwrap_or_default();
        match delta_type {
            "text_delta" => {
                if let Some(text) = field_str(delta, "text") {
                    let events = pump.partial().text(text);
                    pump.emit(events);
                }
            }
            "thinking_delta" => {
                if let Some(thinking) = field_str(delta, "thinking") {
                    let events = pump.partial().thinking(thinking);
                    pump.emit(events);
                }
            }
            "input_json_delta" => {
                if let Some(partial) = field_str(delta, "partial_json")
                    && let Some((id, name)) = self.open_tool.clone()
                {
                    let events = pump.partial().tool_arguments(&id, &name, partial);
                    pump.emit(events);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ApiFormat, ModelId, ModelInfo, ProviderEvent, ProviderId, ThinkingLevel};
    use futures::StreamExt as _;
    use std::sync::Arc;

    fn template() -> AssistantMessage {
        AssistantMessage::pending(
            ApiFormat::AnthropicMessages,
            ProviderId::new("command-code"),
            "claude-test",
            ThinkingLevel::Off,
        )
    }

    /// Drives the real decoder through the shared stream driver, so the frame
    /// loop is covered as well as the vocabulary.
    async fn decode(frames: Vec<SseEvent>) -> Vec<ProviderEvent> {
        let frames: SseStream = Box::pin(futures::stream::iter(frames.into_iter().map(Ok)));
        stream(frames, template()).collect().await
    }

    fn frame(name: &str, value: &Value) -> SseEvent {
        SseEvent {
            event: name.into(),
            data: value.to_string(),
        }
    }

    fn done_message(events: &[ProviderEvent]) -> Arc<AssistantMessage> {
        events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { message } => Some(message.clone()),
                _ => None,
            })
            .expect("done event")
    }

    #[tokio::test]
    async fn decodes_text_thinking_and_tool_use() {
        let events = decode(vec![
            frame(
                "message_start",
                &json!({"type":"message_start","message":{"usage":{"input_tokens":25,"cache_creation_input_tokens":7,"cache_read_input_tokens":3}}}),
            ),
            frame(
                "content_block_start",
                &json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
            ),
            frame(
                "content_block_delta",
                &json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
            ),
            frame(
                "content_block_start",
                &json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            ),
            frame(
                "content_block_delta",
                &json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}),
            ),
            frame(
                "content_block_start",
                &json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"get_time"}}),
            ),
            frame(
                "content_block_delta",
                &json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"tz\":\"UTC\"}"}}),
            ),
            frame(
                "message_delta",
                &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}),
            ),
            frame("message_stop", &json!({"type":"message_stop"})),
        ])
        .await;

        let message = done_message(&events);
        assert_eq!(message.thinking_content(), "hmm");
        assert_eq!(message.text_content(), "answer");
        let call = *message.tool_calls().first().expect("tool call");
        assert_eq!(call.id, "toolu_1");
        assert_eq!(call.arguments, json!({"tz": "UTC"}));
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.usage.input, 25);
        assert_eq!(message.usage.output, 12);
        assert_eq!(message.usage.cache_read, 3);
        assert_eq!(message.usage.cache_write, Some(7));
    }

    #[tokio::test]
    async fn maps_max_tokens_to_length() {
        let events = decode(vec![
            frame(
                "message_start",
                &json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
            ),
            frame(
                "message_delta",
                &json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
            ),
            frame("message_stop", &json!({"type":"message_stop"})),
        ])
        .await;
        assert_eq!(done_message(&events).stop_reason, StopReason::Length);
    }

    #[tokio::test]
    async fn a_tool_call_without_its_stop_event_is_still_completed() {
        // The stream ends after the argument deltas but before
        // `content_block_stop`: the finish sequence must complete the call
        // rather than drop the arguments.
        let events = decode(vec![
            frame(
                "content_block_start",
                &json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_2","name":"get_time"}}),
            ),
            frame(
                "content_block_delta",
                &json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"tz\":\"UTC\"}"}}),
            ),
            frame(
                "message_delta",
                &json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
            ),
            frame("message_stop", &json!({"type":"message_stop"})),
        ])
        .await;
        let message = done_message(&events);
        let call = message
            .tool_calls()
            .first()
            .copied()
            .cloned()
            .expect("call");
        assert_eq!(call.id, "toolu_2");
        assert_eq!(call.arguments, json!({"tz": "UTC"}));
    }

    #[test]
    fn a_system_message_without_text_does_not_become_an_empty_block() {
        let mut request = CompletionRequest {
            model: ModelInfo {
                id: ModelId::new("command-code", "claude-test"),
                display_name: "Claude".into(),
                api_format: ApiFormat::AnthropicMessages,
                context_window: 200_000,
                max_output_tokens: Some(4096),
                supports_reasoning: true,
                supported_modalities: vec![crate::api::Modality::Text],
                pricing: None,
                cost_class: crate::api::CostClass::Unknown,
                base_url: None,
                ..ModelInfo::default()
            },
            messages: vec![
                Message::System(crate::api::SystemMessage::text("be terse", 0)),
                Message::System(crate::api::SystemMessage::text("", 1)),
                Message::user_text("hi"),
            ],
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            max_output_tokens: None,
            session_id: None,
        };
        let encoded = body(&request, true);
        assert_eq!(encoded["system"], "be terse");
        let empty_te = encoded["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| {
                message["content"].as_array().is_some_and(|content| {
                    content
                        .iter()
                        .any(|block| block["text"].as_str() == Some(""))
                })
            })
            .count();
        assert_eq!(empty_te, 0, "no empty text blocks are sent");

        // A section on a later message still reaches the prompt.
        let mut delta = crate::api::SystemMessage::text("", 2);
        delta
            .sections
            .insert("tools".into(), "use the tools".into());
        request.messages.push(Message::System(delta));
        let encoded = body(&request, true);
        assert!(
            encoded["system"]
                .as_str()
                .unwrap_or("")
                .contains("use the tools")
        );
    }

    #[test]
    fn body_puts_the_prompt_in_system_and_tools_as_input_schema() {
        let request = CompletionRequest {
            model: ModelInfo {
                id: ModelId::new("command-code", "claude-test"),
                display_name: "Claude".into(),
                api_format: ApiFormat::AnthropicMessages,
                context_window: 200_000,
                max_output_tokens: Some(4096),
                supports_reasoning: true,
                supported_modalities: vec![crate::api::Modality::Text],
                pricing: None,
                cost_class: crate::api::CostClass::Unknown,
                base_url: None,
                ..ModelInfo::default()
            },
            messages: vec![
                Message::System(crate::api::SystemMessage::text("be terse", 0)),
                Message::user_text("hi"),
            ],
            tools: vec![crate::api::ToolDeclaration {
                name: "get_time".into(),
                description: "time".into(),
                parameters: json!({"type": "object"}),
            }],
            thinking_level: ThinkingLevel::Off,
            max_output_tokens: None,
            session_id: None,
        };
        let first = body(&request, true);
        assert_eq!(first["system"], "be terse");
        assert_eq!(first["max_tokens"], 4096);
        assert_eq!(first["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(first["messages"][0]["role"], "user");

        let mut request = request;
        request
            .messages
            .push(Message::ToolResult(crate::api::ToolResultMessage {
                tool_call_id: "toolu_1".into(),
                tool_name: "get_time".into(),
                content: vec![Content::text("12:00")],
                details: None,
                usage: None,
                is_error: false,
                duration_ms: None,
                timestamp: 0,
            }));
        let payload = body(&request, true);
        assert_eq!(payload["messages"][1]["content"][0]["type"], "tool_result");
        assert_eq!(
            payload["messages"][1]["content"][0]["tool_use_id"],
            "toolu_1"
        );
    }

    fn thinking_request(
        model: &str,
        level: ThinkingLevel,
        max_tokens: Option<u32>,
    ) -> CompletionRequest {
        CompletionRequest {
            model: ModelInfo {
                id: ModelId::new("command-code", model),
                display_name: model.to_string(),
                api_format: ApiFormat::AnthropicMessages,
                context_window: 200_000,
                max_output_tokens: Some(4_096),
                supports_reasoning: true,
                supported_modalities: vec![crate::api::Modality::Text],
                pricing: None,
                cost_class: crate::api::CostClass::Unknown,
                base_url: None,
                capabilities: crate::api::ModelCapabilities {
                    reasoning: Support::Supported,
                    ..crate::api::ModelCapabilities::default()
                },
                ..ModelInfo::default()
            },
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            thinking_level: level,
            max_output_tokens: max_tokens,
            session_id: None,
        }
    }

    #[test]
    fn adaptive_thinking_is_sent_to_newer_claude_models() {
        let request = thinking_request("claude-opus-5-5", ThinkingLevel::High, Some(8_192));
        let payload = body(&request, true);
        assert_eq!(payload["thinking"]["type"], "adaptive");
        assert_eq!(payload["thinking"]["display"], "summarized");
        assert_eq!(payload["output_config"]["effort"], "high");
        assert!(payload.get("budget_tokens").is_none());
    }

    #[test]
    fn older_models_get_a_budget_that_leaves_room_for_the_answer() {
        let request = thinking_request("claude-sonnet-4-5", ThinkingLevel::High, Some(4_096));
        let payload = body(&request, true);
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert_eq!(payload["thinking"]["budget_tokens"], 3_072);
        assert_eq!(payload["thinking"]["display"], "summarized");
        assert!(payload.get("output_config").is_none());
    }

    #[test]
    fn thinking_is_not_sent_when_off_too_tight_or_explicitly_unsupported() {
        let off = thinking_request("claude-opus-5-5", ThinkingLevel::Off, Some(8_192));
        assert!(body(&off, true).get("thinking").is_none());

        let tight = thinking_request("claude-sonnet-4-5", ThinkingLevel::High, Some(2_000));
        assert!(
            body(&tight, true).get("thinking").is_none(),
            "there is no room for a 1024-token budget plus an answer"
        );

        let mut unsupported = thinking_request("claude-opus-5-5", ThinkingLevel::High, Some(8_192));
        unsupported.model.capabilities.reasoning = Support::Unsupported;
        assert!(body(&unsupported, true).get("thinking").is_none());
    }
}
