//! `OpenAI` Chat Completions: request body and SSE decoder.
//!
//! The gateway emits two non-standard things that matter: `delta.reasoning` for
//! reasoning tokens (instead of `reasoning_content`) and `usage` on the final
//! chunk without any opt-in flag.

use std::collections::BTreeMap;

use crate::api::{
    AssistantMessage, CompletionRequest, Content, Message, ProviderStream, StopReason, Usage,
};
use crate::providers::protocols::ChatUsage;
use crate::providers::protocols::wire::{Format, Pump};
use crate::providers::transport::{SseEvent, SseStream, field_str, field_u64};
use serde_json::{Value, json};

/// Builds the request body.
#[must_use]
pub fn body(request: &CompletionRequest, stream: bool) -> Value {
    let mut messages = Vec::new();
    // Sections are merged across the transcript (last wins), then attached to
    // the first system message so the prompt carries one copy of each.
    let mut sections = crate::api::merged_sections(&request.messages);
    for message in &request.messages {
        match message {
            Message::System(system) => {
                let mut text = system.text_content();
                for section in sections.drain(..) {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&section);
                }
                if text.trim().is_empty() {
                    continue;
                }
                messages.push(json!({"role": "system", "content": text}));
            }
            Message::User(user) => {
                let content = user
                    .content
                    .iter()
                    .filter_map(user_part)
                    .collect::<Vec<_>>();
                messages.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant(assistant) => {
                let text = assistant.text_content();
                let calls = assistant
                    .tool_calls()
                    .into_iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.arguments.to_string(),
                            }
                        })
                    })
                    .collect::<Vec<_>>();
                let mut entry = json!({"role": "assistant", "content": text});
                if !calls.is_empty() {
                    entry["tool_calls"] = Value::Array(calls);
                }
                messages.push(entry);
            }
            Message::ToolResult(result) => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|content| content.as_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": result.tool_call_id,
                    "content": text,
                }));
            }
        }
    }

    let mut payload = json!({
        "model": request.model.id.model,
        "stream": stream,
        "messages": messages,
    });
    if let Some(effort) = crate::providers::transport::advertised_reasoning_effort(request) {
        payload["reasoning_effort"] = json!(effort);
    }
    if !request.tools.is_empty() {
        payload["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        }
                    })
                })
                .collect(),
        );
    }
    if let Some(max_tokens) = request.max_output_tokens {
        payload["max_tokens"] = json!(max_tokens);
    }
    payload
}

fn user_part(content: &Content) -> Option<Value> {
    match content {
        Content::Text(text) => Some(json!({"type": "text", "text": text.text})),
        Content::Image(image) => Some(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:{};base64,{}", image.mime_type, image.data)},
        })),
        Content::Thinking(_) | Content::ToolCall(_) => None,
    }
}

/// Accumulated tool call of one streaming message.
#[derive(Default)]
struct ToolBuffer {
    id: String,
    name: String,
    arguments: String,
}

/// Decoding state: the tool calls in progress, the usage and the stop reason.
///
/// The response and its event queue belong to the shared driver
/// ([`crate::providers::protocols::wire::Pump`]); what is left here is what the chat wire
/// actually says.
#[derive(Default)]
struct ChatDecoder {
    tools: BTreeMap<u64, ToolBuffer>,
    usage: Usage,
    stop: Option<StopReason>,
    raw_stop: Option<String>,
}

/// Turns a chat-completions SSE stream into normalised provider events.
#[must_use]
pub fn stream(events: SseStream, message: AssistantMessage) -> ProviderStream {
    crate::providers::protocols::wire::drive(events, message, ChatDecoder::default())
}

impl Format for ChatDecoder {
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
        self.handle_value(pump, &value);
    }

    fn close(&mut self, pump: &mut Pump) {
        pump.close_blocks();
        for buffer in std::mem::take(&mut self.tools).into_values() {
            pump.add_tool_call(&buffer.id, &buffer.name, &buffer.arguments);
        }
    }

    fn usage(&self) -> Usage {
        self.usage
    }

    fn stop(&self) -> Option<StopReason> {
        self.stop
    }

    fn raw_stop(&self) -> Option<String> {
        self.raw_stop.clone()
    }
}

impl ChatDecoder {
    fn handle_value(&mut self, pump: &mut Pump, value: &Value) {
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let message = field_str(error, "message")
                .unwrap_or("provider returned an error event")
                .to_string();
            pump.fail(&message);
            return;
        }

        if let Some(usage) = value.get("usage").filter(|usage| usage.is_object())
            && let Ok(parsed) = serde_json::from_value::<ChatUsage>(usage.clone())
        {
            self.usage = parsed.normalize();
        }

        let Some(choice) = value.get("choices").and_then(|choices| choices.get(0)) else {
            return;
        };
        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) =
                field_str(delta, "reasoning").or_else(|| field_str(delta, "reasoning_content"))
            {
                let events = pump.partial().thinking(reasoning);
                pump.emit(events);
            }
            if let Some(content) = field_str(delta, "content") {
                let events = pump.partial().text(content);
                pump.emit(events);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.accumulate_tool(call);
                }
            }
        }
        if let Some(reason) = field_str(choice, "finish_reason") {
            pump.mark_terminal();
            self.raw_stop = Some(reason.to_string());
            self.stop = Some(match reason {
                "length" | "max_tokens" => StopReason::Length,
                "tool_calls" | "function_call" => StopReason::ToolUse,
                _ => StopReason::Stop,
            });
        }
    }

    fn accumulate_tool(&mut self, call: &Value) {
        let index = field_u64(call, "index").unwrap_or(0);
        let buffer = self.tools.entry(index).or_default();
        if let Some(id) = field_str(call, "id") {
            buffer.id = id.to_string();
        }
        if let Some(function) = call.get("function") {
            if let Some(name) = field_str(function, "name") {
                buffer.name = name.to_string();
            }
            if let Some(arguments) = field_str(function, "arguments") {
                buffer.arguments.push_str(arguments);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{ApiFormat, ModelId, ModelInfo, ProviderEvent, ProviderId, ThinkingLevel};
    use futures::StreamExt;

    fn model() -> ModelInfo {
        ModelInfo {
            id: ModelId::new("command-code", "recursive/flint-v1.0:free"),
            display_name: "Flint".into(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![crate::api::Modality::Text],
            pricing: None,
            cost_class: crate::api::CostClass::VerifiedFree,
            base_url: None,
            ..ModelInfo::default()
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: model(),
            messages: vec![
                Message::System(crate::api::SystemMessage::text("be terse", 0)),
                Message::user_text("Reply with exactly: HARNESS_OK"),
            ],
            tools: vec![crate::api::ToolDeclaration {
                name: "get_time".into(),
                description: "returns the time".into(),
                parameters: json!({"type": "object"}),
            }],
            thinking_level: ThinkingLevel::Off,
            max_output_tokens: Some(32),
            session_id: None,
        }
    }

    #[test]
    fn reasoning_effort_is_sent_only_when_the_catalog_advertises_it() {
        let mut request = request();
        request.thinking_level = ThinkingLevel::High;
        assert!(
            body(&request, true).get("reasoning_effort").is_none(),
            "the live catalog publishes no levels, so nothing is invented"
        );
        request.model.capabilities.reasoning_levels = vec!["low".into(), "high".into()];
        assert_eq!(body(&request, true)["reasoning_effort"], "high");
        request.thinking_level = ThinkingLevel::XHigh;
        assert!(body(&request, true).get("reasoning_effort").is_none());
    }

    #[test]
    fn body_uses_system_role_and_includes_tools() {
        let body = body(&request(), true);
        assert_eq!(body["model"], "recursive/flint-v1.0:free");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "be terse");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"][0]["type"], "text");
        assert_eq!(body["tools"][0]["function"]["name"], "get_time");
        assert_eq!(body["max_tokens"], 32);
    }

    #[test]
    fn prompt_sections_are_appended_once_even_when_a_later_message_replaces_them() {
        let mut request = request();
        let mut leading = crate::api::SystemMessage::text("be terse", 0);
        leading
            .sections
            .insert("tools".into(), "old guidance".into());
        let mut delta = crate::api::SystemMessage::text("", 1);
        delta.sections.insert("tools".into(), "new guidance".into());
        request.messages = vec![
            Message::System(leading),
            Message::System(delta),
            Message::user_text("hi"),
        ];

        let body = body(&request, true);
        let text = body["messages"][0]["content"]
            .as_str()
            .expect("system content");
        assert!(text.starts_with("be terse"));
        assert!(text.contains("new guidance"));
        assert!(!text.contains("old guidance"), "the stale section is gone");
        assert_eq!(text.matches("new guidance").count(), 1);
    }

    #[test]
    fn a_system_message_without_text_is_not_sent() {
        let mut request = request();
        request.messages = vec![
            Message::System(crate::api::SystemMessage::text("be terse", 0)),
            Message::System(crate::api::SystemMessage::text("", 1)),
            Message::user_text("hi"),
        ];
        let body = body(&request, true);
        let system_entries = body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter(|message| message["role"] == "system")
            .count();
        assert_eq!(system_entries, 1, "an empty system message is dropped");
    }

    #[test]
    fn assistant_tool_calls_are_replayed() {
        let mut request = request();
        let mut assistant = AssistantMessage::pending(
            ApiFormat::OpenAiChatCompletions,
            ProviderId::new("command-code"),
            "m",
            ThinkingLevel::Off,
        );
        assistant.content.push(Content::text("calling"));
        assistant
            .content
            .push(Content::ToolCall(crate::api::ToolCall::new(
                "call-1",
                "get_time",
                json!({"tz": "UTC"}),
            )));
        request.messages.push(Message::Assistant(assistant));
        let body = body(&request, true);
        let replayed = &body["messages"][2];
        assert_eq!(replayed["tool_calls"][0]["id"], "call-1");
        assert_eq!(
            replayed["tool_calls"][0]["function"]["arguments"],
            "{\"tz\":\"UTC\"}"
        );
    }

    #[test]
    fn tool_results_use_the_tool_role() {
        let mut request = request();
        request
            .messages
            .push(Message::ToolResult(crate::api::ToolResultMessage {
                tool_call_id: "call-1".into(),
                tool_name: "get_time".into(),
                content: vec![Content::text("12:00")],
                details: None,
                usage: None,
                is_error: false,
                duration_ms: None,
                timestamp: 0,
            }));
        let body = body(&request, true);
        assert_eq!(body["messages"][2]["role"], "tool");
        assert_eq!(body["messages"][2]["tool_call_id"], "call-1");
    }

    #[tokio::test]
    async fn decoder_streams_reasoning_text_and_usage() {
        let chunks = [
            json!({"choices":[{"index":0,"delta":{"reasoning":"need"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"HARNESS"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"content":"_OK"},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
                   "usage":{"prompt_tokens":10,"completion_tokens":32,"total_tokens":42,
                            "prompt_tokens_details":{"cached_tokens":4},
                            "completion_tokens_details":{"reasoning_tokens":27},
                            "cache_creation_input_tokens":0}}),
        ];
        let events = chunks
            .into_iter()
            .map(|chunk| {
                Ok(SseEvent {
                    event: "message".into(),
                    data: chunk.to_string(),
                })
            })
            .chain(std::iter::once(Ok(SseEvent {
                event: "message".into(),
                data: "[DONE]".into(),
            })));
        let stream = stream(
            Box::pin(futures::stream::iter(events)),
            AssistantMessage::pending(
                ApiFormat::OpenAiChatCompletions,
                ProviderId::new("command-code"),
                "recursive/flint-v1.0:free",
                ThinkingLevel::Off,
            ),
        );
        let collected: Vec<ProviderEvent> = stream.collect().await;
        assert!(matches!(
            collected.first(),
            Some(ProviderEvent::Start { .. })
        ));
        let final_message = collected
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { message } => Some(message.clone()),
                _ => None,
            })
            .expect("done event");
        assert_eq!(final_message.text_content(), "HARNESS_OK");
        assert_eq!(final_message.thinking_content(), "need");
        assert_eq!(final_message.usage.input, 10);
        assert_eq!(final_message.usage.output, 32);
        assert_eq!(final_message.usage.cache_read, 4);
        assert_eq!(final_message.usage.reasoning, Some(27));
        assert_eq!(final_message.stop_reason, StopReason::Stop);
    }

    #[tokio::test]
    async fn decoder_assembles_tool_calls_from_argument_deltas() {
        let chunks = [
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"get_time","arguments":""}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"tz\":"}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"UTC\"}"}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                   "usage":{"prompt_tokens":5,"completion_tokens":7,"total_tokens":12}}),
        ];
        let events = chunks.into_iter().map(|chunk| {
            Ok(SseEvent {
                event: "message".into(),
                data: chunk.to_string(),
            })
        });
        let stream = stream(
            Box::pin(futures::stream::iter(events)),
            AssistantMessage::pending(
                ApiFormat::OpenAiChatCompletions,
                ProviderId::new("command-code"),
                "m",
                ThinkingLevel::Off,
            ),
        );
        let collected: Vec<ProviderEvent> = stream.collect().await;
        let call = collected
            .iter()
            .find_map(|event| match event {
                ProviderEvent::ToolCallEnd { tool_call, .. } => Some(tool_call.clone()),
                _ => None,
            })
            .expect("tool call");
        assert_eq!(call.name, "get_time");
        assert_eq!(call.arguments, json!({"tz": "UTC"}));
        let done = collected
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { message } => Some(message.clone()),
                _ => None,
            })
            .expect("done");
        assert_eq!(done.stop_reason, StopReason::ToolUse);
    }

    #[tokio::test]
    async fn decoder_reports_error_events() {
        let events = [Ok(SseEvent {
            event: "message".into(),
            data: json!({"error":{"message":"upstream exploded","type":"server_error"}})
                .to_string(),
        })];
        let stream = stream(
            Box::pin(futures::stream::iter(events)),
            AssistantMessage::pending(
                ApiFormat::OpenAiChatCompletions,
                ProviderId::new("command-code"),
                "m",
                ThinkingLevel::Off,
            ),
        );
        let collected: Vec<ProviderEvent> = stream.collect().await;
        match collected.last() {
            Some(ProviderEvent::Error { message }) => {
                assert_eq!(message.stop_reason, StopReason::Error);
                assert!(
                    message
                        .error_message
                        .as_deref()
                        .unwrap_or_default()
                        .contains("upstream exploded")
                );
            }
            other => panic!("expected an error event, got {other:?}"),
        }
    }
}
