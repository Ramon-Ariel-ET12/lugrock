//! `OpenAI` Chat Completions: request body and SSE decoder.
//!
//! The gateway emits two non-standard things that matter: `delta.reasoning` for
//! reasoning tokens (instead of `reasoning_content`) and `usage` on the final
//! chunk without any opt-in flag.

use std::collections::BTreeMap;
use std::collections::VecDeque;

use futures::StreamExt;
use harness_api::{
    AssistantMessage, CompletionRequest, Content, Message, PartialResponse, ProviderEvent,
    ProviderStream, StopReason,
};
use serde_json::{Value, json};

use super::{SseEvent, SseStream, field_str, field_u64};
use provider_protocols::ChatUsage;

/// Builds the request body.
#[must_use]
pub fn body(request: &CompletionRequest, stream: bool) -> Value {
    let mut messages = Vec::new();
    // Sections are merged across the transcript (last wins), then attached to
    // the first system message so the prompt carries one copy of each.
    let mut sections = harness_api::merged_sections(&request.messages);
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
    if let Some(effort) = super::advertised_reasoning_effort(request) {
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

struct ChatDecoder {
    events: SseStream,
    partial: PartialResponse,
    pending: VecDeque<ProviderEvent>,
    tools: BTreeMap<u64, ToolBuffer>,
    usage: harness_api::Usage,
    stop: Option<StopReason>,
    raw_stop: Option<String>,
    terminal: bool,
    finished: bool,
}

/// Turns a chat-completions SSE stream into normalised provider events.
#[must_use]
pub fn stream(events: SseStream, message: AssistantMessage) -> ProviderStream {
    let (partial, start) = PartialResponse::start(message);
    let mut pending = VecDeque::new();
    pending.push_back(start);
    let state = ChatDecoder {
        events,
        partial,
        pending,
        tools: BTreeMap::new(),
        usage: harness_api::Usage::default(),
        stop: None,
        raw_stop: None,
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
                Some(Err(error)) => {
                    state.fail(&error.to_string());
                }
                None => {
                    // A stream that just stops is not a finished response. The
                    // documented shape carries `[DONE]` or a `finish_reason`;
                    // anything else is reported instead of fabricated as `Done`.
                    if state.terminal {
                        state.complete();
                    } else {
                        state.fail_unterminated();
                    }
                }
            }
        }
    }))
}

impl ChatDecoder {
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
        self.handle_value(&value);
    }

    fn handle_value(&mut self, value: &Value) {
        if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
            let message = field_str(error, "message")
                .unwrap_or("provider returned an error event")
                .to_string();
            self.fail(&message);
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
                let events = self.partial.thinking(reasoning);
                self.pending.extend(events);
            }
            if let Some(content) = field_str(delta, "content") {
                let events = self.partial.text(content);
                self.pending.extend(events);
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.accumulate_tool(call);
                }
            }
        }
        if let Some(reason) = field_str(choice, "finish_reason") {
            self.terminal = true;
            self.raw_stop = Some(reason.to_string());
            self.stop = Some(match reason {
                "length" | "max_tokens" => StopReason::Length,
                "tool_calls" | "function_call" => StopReason::ToolUse,
                _ => StopReason::Stop,
            });
        }
        if field_u64(choice, "index").is_none() && choice.get("delta").is_none() {
            // Non-streaming shape: nothing to do for the stream decoder.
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

    fn complete(&mut self) {
        if self.finished {
            return;
        }
        let had_tools = !self.tools.is_empty();
        self.pending.extend(self.partial.close());
        for buffer in std::mem::take(&mut self.tools).into_values() {
            let events = self
                .partial
                .add_tool_call(&buffer.id, &buffer.name, &buffer.arguments);
            self.pending.extend(events);
        }
        let stop = match self.stop {
            Some(stop) => stop,
            None if had_tools => StopReason::ToolUse,
            None => StopReason::Stop,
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

    /// Reports a stream that stopped without a terminal event.
    fn fail_unterminated(&mut self) {
        self.fail(harness_api::NOT_TERMINATED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{ApiFormat, ModelId, ModelInfo, ProviderId, ThinkingLevel};

    fn model() -> ModelInfo {
        ModelInfo {
            id: ModelId::new("command-code", "recursive/flint-v1.0:free"),
            display_name: "Flint".into(),
            api_format: ApiFormat::OpenAiChatCompletions,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![harness_api::Modality::Text],
            pricing: None,
            cost_class: harness_api::CostClass::VerifiedFree,
            base_url: None,
            ..ModelInfo::default()
        }
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: model(),
            messages: vec![
                Message::System(harness_api::SystemMessage::text("be terse", 0)),
                Message::user_text("Reply with exactly: HARNESS_OK"),
            ],
            tools: vec![harness_api::ToolDeclaration {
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
        let mut leading = harness_api::SystemMessage::text("be terse", 0);
        leading
            .sections
            .insert("tools".into(), "old guidance".into());
        let mut delta = harness_api::SystemMessage::text("", 1);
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
            Message::System(harness_api::SystemMessage::text("be terse", 0)),
            Message::System(harness_api::SystemMessage::text("", 1)),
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
            .push(Content::ToolCall(harness_api::ToolCall::new(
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
            .push(Message::ToolResult(harness_api::ToolResultMessage {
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
