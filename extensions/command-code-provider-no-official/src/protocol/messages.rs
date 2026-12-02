//! Anthropic Messages: request body and SSE decoder.
//!
//! Command Code serves Claude models, and a few open models, on `/v1/messages`
//! only. The route is implemented and fixture-tested; the free models in the
//! live catalog advertise `/chat/completions` and `/responses`, so this path
//! has no live coverage by design (see docs/limitations.md).

use std::collections::VecDeque;

use futures::StreamExt;
use harness_api::{
    AssistantMessage, CompletionRequest, Content, Message, ModelCapability, ProviderEvent,
    ProviderStream, StopReason, Support, Usage,
};
use serde_json::{Value, json};

use super::{SseEvent, SseStream, field_str};
use crate::partial::PartialResponse;
use crate::usage::AnthropicUsage;

/// Builds the request body.
#[must_use]
pub fn body(request: &CompletionRequest, stream: bool) -> Value {
    let mut system = String::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut sections = super::merged_sections(&request.messages);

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
        harness_api::ThinkingLevel::Minimal => 1_024,
        harness_api::ThinkingLevel::Low => 2_048,
        harness_api::ThinkingLevel::Medium => 8_192,
        harness_api::ThinkingLevel::High
        | harness_api::ThinkingLevel::XHigh
        | harness_api::ThinkingLevel::Max => 16_384,
        harness_api::ThinkingLevel::Off => 0,
    }
}

fn thinking_effort(request: &CompletionRequest) -> &'static str {
    match request.thinking_level {
        harness_api::ThinkingLevel::Minimal
        | harness_api::ThinkingLevel::Low
        | harness_api::ThinkingLevel::Off => "low",
        harness_api::ThinkingLevel::Medium => "medium",
        harness_api::ThinkingLevel::High
        | harness_api::ThinkingLevel::XHigh
        | harness_api::ThinkingLevel::Max => "high",
    }
}

struct MessagesDecoder {
    events: SseStream,
    partial: PartialResponse,
    pending: VecDeque<ProviderEvent>,
    usage: Usage,
    raw_stop: Option<String>,
    /// Identity of the tool call opened by `content_block_start`.
    open_tool: Option<(String, String)>,
    terminal: bool,
    finished: bool,
}

/// Turns an Anthropic Messages SSE stream into normalised provider events.
#[must_use]
pub fn stream(events: SseStream, message: AssistantMessage) -> ProviderStream {
    let (partial, start) = PartialResponse::start(message);
    let mut pending = VecDeque::new();
    pending.push_back(start);
    let state = MessagesDecoder {
        events,
        partial,
        pending,
        usage: Usage::default(),
        raw_stop: None,
        open_tool: None,
        terminal: false,
        finished: false,
    };
    Box::pin(futures::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(event) = state.pending.pop_front() {
                return Some((event, state));
            }
            if state.finished {
                return None;
            }
            match state.events.next().await {
                Some(Ok(event)) => state.handle(&event),
                Some(Err(error)) => state.fail(&error.to_string()),
                None => {
                    if state.terminal {
                        state.complete();
                    } else {
                        state.fail("the stream ended before a terminal event");
                    }
                }
            }
        }
    }))
}

impl MessagesDecoder {
    fn handle(&mut self, event: &SseEvent) {
        if event.is_done() {
            self.terminal = true;
            self.complete();
            return;
        }
        if event.data.trim().is_empty() {
            return;
        }
        let value = match event.json() {
            Ok(value) => value,
            Err(error) => {
                self.fail(&error.to_string());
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
                    self.start_block(block);
                }
            }
            "content_block_delta" => {
                if let Some(delta) = value.get("delta") {
                    self.apply_delta(delta);
                }
            }
            "content_block_stop" => {
                if let Some((id, name)) = self.open_tool.take() {
                    let events = self.partial.tool_call_end(&id, &name);
                    self.pending.extend(events);
                } else {
                    let events = self.partial.close();
                    self.pending.extend(events);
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
            "message_stop" => {
                self.terminal = true;
                self.complete();
            }
            "error" => {
                let message = value
                    .get("error")
                    .and_then(|error| field_str(error, "message"))
                    .unwrap_or("the message failed");
                self.fail(message);
            }
            _ => {}
        }
    }

    fn start_block(&mut self, block: &Value) {
        let block_type = field_str(block, "type").unwrap_or_default();
        match block_type {
            "text" => {
                if let Some(text) = field_str(block, "text")
                    && !text.is_empty()
                {
                    let events = self.partial.text(text);
                    self.pending.extend(events);
                }
            }
            "thinking" => {
                if let Some(thinking) = field_str(block, "thinking")
                    && !thinking.is_empty()
                {
                    let events = self.partial.thinking(thinking);
                    self.pending.extend(events);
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

    fn apply_delta(&mut self, delta: &Value) {
        let delta_type = field_str(delta, "type").unwrap_or_default();
        match delta_type {
            "text_delta" => {
                if let Some(text) = field_str(delta, "text") {
                    let events = self.partial.text(text);
                    self.pending.extend(events);
                }
            }
            "thinking_delta" => {
                if let Some(thinking) = field_str(delta, "thinking") {
                    let events = self.partial.thinking(thinking);
                    self.pending.extend(events);
                }
            }
            "input_json_delta" => {
                if let Some(partial) = field_str(delta, "partial_json")
                    && let Some((id, name)) = self.open_tool.clone()
                {
                    let events = self.partial.tool_arguments(&id, &name, partial);
                    self.pending.extend(events);
                }
            }
            _ => {}
        }
    }

    fn complete(&mut self) {
        if self.finished {
            return;
        }
        if let Some((id, name)) = self.open_tool.take() {
            let events = self.partial.tool_call_end(&id, &name);
            self.pending.extend(events);
        }
        self.pending.extend(self.partial.close());
        let stop = match self.raw_stop.as_deref() {
            Some("max_tokens") => StopReason::Length,
            Some("tool_use") => StopReason::ToolUse,
            // `end_turn`, `stop_sequence`, an unknown reason or no reason at all.
            Some(_) | None => StopReason::Stop,
        };
        let event = self.partial.finish(self.usage, stop, self.raw_stop.clone());
        self.pending.push_back(event);
        self.finished = true;
    }

    fn fail(&mut self, message: &str) {
        let event = self.partial.fail(message);
        self.pending.push_back(event);
        self.finished = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{ApiFormat, ModelId, ModelInfo, ProviderId, ThinkingLevel};

    struct Decoder {
        inner: MessagesDecoder,
    }

    fn decoder() -> Decoder {
        let message = AssistantMessage::pending(
            ApiFormat::AnthropicMessages,
            ProviderId::new("command-code"),
            "claude-test",
            ThinkingLevel::Off,
        );
        let (partial, start) = PartialResponse::start(message);
        let mut pending = VecDeque::new();
        pending.push_back(start);
        Decoder {
            inner: MessagesDecoder {
                events: Box::pin(futures::stream::empty()),
                partial,
                pending,
                usage: Usage::default(),
                raw_stop: None,
                open_tool: None,
                terminal: false,
                finished: false,
            },
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn feed(decoder: &mut Decoder, name: &str, value: Value) {
        let event = SseEvent {
            event: name.into(),
            data: value.to_string(),
        };
        decoder.inner.handle(&event);
    }

    #[test]
    fn decodes_text_thinking_and_tool_use() {
        let mut decoder = decoder();
        feed(
            &mut decoder,
            "message_start",
            json!({"type":"message_start","message":{"usage":{"input_tokens":25,"cache_creation_input_tokens":7,"cache_read_input_tokens":3}}}),
        );
        feed(
            &mut decoder,
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}),
        );
        feed(
            &mut decoder,
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}),
        );
        feed(
            &mut decoder,
            "content_block_start",
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        );
        feed(
            &mut decoder,
            "content_block_delta",
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}),
        );
        feed(
            &mut decoder,
            "content_block_start",
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"get_time"}}),
        );
        feed(
            &mut decoder,
            "content_block_delta",
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"tz\":\"UTC\"}"}}),
        );
        feed(
            &mut decoder,
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}),
        );
        feed(&mut decoder, "message_stop", json!({"type":"message_stop"}));

        let events: Vec<ProviderEvent> = decoder.inner.pending.drain(..).collect();
        let message = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { message } => Some(message.clone()),
                _ => None,
            })
            .expect("done event");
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

    #[test]
    fn maps_max_tokens_to_length() {
        let mut decoder = decoder();
        feed(
            &mut decoder,
            "message_start",
            json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
        );
        feed(
            &mut decoder,
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":9}}),
        );
        feed(&mut decoder, "message_stop", json!({"type":"message_stop"}));
        let events: Vec<ProviderEvent> = decoder.inner.pending.drain(..).collect();
        let message = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { message } => Some(message.clone()),
                _ => None,
            })
            .expect("done");
        assert_eq!(message.stop_reason, StopReason::Length);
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
                supported_modalities: vec![harness_api::Modality::Text],
                pricing: None,
                cost_class: harness_api::CostClass::Unknown,
                base_url: None,
                ..ModelInfo::default()
            },
            messages: vec![
                Message::System(harness_api::SystemMessage::text("be terse", 0)),
                Message::System(harness_api::SystemMessage::text("", 1)),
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
        let mut delta = harness_api::SystemMessage::text("", 2);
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
                supported_modalities: vec![harness_api::Modality::Text],
                pricing: None,
                cost_class: harness_api::CostClass::Unknown,
                base_url: None,
                ..ModelInfo::default()
            },
            messages: vec![
                Message::System(harness_api::SystemMessage::text("be terse", 0)),
                Message::user_text("hi"),
            ],
            tools: vec![harness_api::ToolDeclaration {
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
            .push(Message::ToolResult(harness_api::ToolResultMessage {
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
                supported_modalities: vec![harness_api::Modality::Text],
                pricing: None,
                cost_class: harness_api::CostClass::Unknown,
                base_url: None,
                capabilities: harness_api::ModelCapabilities {
                    reasoning: Support::Supported,
                    ..harness_api::ModelCapabilities::default()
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
