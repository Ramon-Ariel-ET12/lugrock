//! `OpenAI` Responses: request body and SSE decoder.
//!
//! The gateway streams `response.reasoning.delta` / `response.output_text.delta`
//! and puts usage on the terminal `response.completed` event.

use std::collections::VecDeque;

use futures::StreamExt;
use harness_api::{
    AssistantMessage, CompletionRequest, Content, Message, ProviderEvent, ProviderStream,
    StopReason,
};
use serde_json::{Value, json};

use super::{SseEvent, SseStream, field_str};
use crate::partial::PartialResponse;
use crate::usage::ResponsesUsage;

/// Builds the request body.
#[must_use]
pub fn body(request: &CompletionRequest, stream: bool) -> Value {
    let mut instructions = String::new();
    let mut input: Vec<Value> = Vec::new();
    let mut sections = super::merged_sections(&request.messages);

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
                if instructions.is_empty() {
                    instructions = text;
                } else {
                    input.push(json!({
                        "role": "system",
                        "content": [{"type": "input_text", "text": text}],
                    }));
                }
            }
            Message::User(user) => {
                let content = user
                    .content
                    .iter()
                    .filter_map(|content| match content {
                        Content::Text(text) => {
                            Some(json!({"type": "input_text", "text": text.text}))
                        }
                        Content::Image(image) => Some(json!({
                            "type": "input_image",
                            "image_url": format!(
                                "data:{};base64,{}",
                                image.mime_type, image.data
                            ),
                        })),
                        Content::Thinking(_) | Content::ToolCall(_) => None,
                    })
                    .collect::<Vec<_>>();
                input.push(json!({"role": "user", "content": content}));
            }
            Message::Assistant(assistant) => {
                let text = assistant.text_content();
                if !text.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                for call in assistant.tool_calls() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments.to_string(),
                    }));
                }
            }
            Message::ToolResult(result) => {
                let text = result
                    .content
                    .iter()
                    .filter_map(|content| content.as_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": result.tool_call_id,
                    "output": text,
                }));
            }
        }
    }

    let mut payload = json!({
        "model": request.model.id.model,
        "stream": stream,
        "input": input,
    });
    if !instructions.is_empty() {
        payload["instructions"] = json!(instructions);
    }
    if let Some(effort) = super::advertised_reasoning_effort(request) {
        payload["reasoning"] = json!({"effort": effort});
    }
    if !request.tools.is_empty() {
        payload["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    })
                })
                .collect(),
        );
    }
    if let Some(max_tokens) = request.max_output_tokens {
        payload["max_output_tokens"] = json!(max_tokens);
    }
    payload
}

struct ResponsesDecoder {
    events: SseStream,
    partial: PartialResponse,
    pending: VecDeque<ProviderEvent>,
    usage: harness_api::Usage,
    /// Tool calls in progress, keyed by the response's `output_index`.
    tools: std::collections::BTreeMap<u64, ResponsesTool>,
    /// Most recent tool item, used when a delta omits `output_index`.
    last_tool: Option<u64>,
    stop: StopReason,
    terminal: bool,
    finished: bool,
}

#[derive(Default)]
struct ResponsesTool {
    call_id: String,
    name: String,
    arguments: String,
    done: bool,
}

/// Turns a Responses SSE stream into normalised provider events.
#[must_use]
pub fn stream(events: SseStream, message: AssistantMessage) -> ProviderStream {
    let (partial, start) = PartialResponse::start(message);
    let mut pending = VecDeque::new();
    pending.push_back(start);
    let state = ResponsesDecoder {
        events,
        partial,
        pending,
        usage: harness_api::Usage::default(),
        tools: std::collections::BTreeMap::new(),
        last_tool: None,
        stop: StopReason::Stop,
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

impl ResponsesDecoder {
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
        let kind = field_str(&value, "type").unwrap_or(event.event.as_str());
        match kind {
            "response.reasoning.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary.delta" => {
                if let Some(delta) = field_str(&value, "delta") {
                    let events = self.partial.thinking(delta);
                    self.pending.extend(events);
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = field_str(&value, "delta") {
                    let events = self.partial.text(delta);
                    self.pending.extend(events);
                }
            }
            "response.output_item.added" => {
                if let Some(item) = value.get("item") {
                    self.track_item(&value, item, false);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.track_item(&value, item, true);
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = field_str(&value, "delta") {
                    self.push_arguments(&value, delta);
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(arguments) = field_str(&value, "arguments") {
                    self.set_arguments(&value, arguments);
                }
            }
            "response.completed" => {
                if let Some(usage) = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    && let Ok(parsed) = serde_json::from_value::<ResponsesUsage>(usage.clone())
                {
                    self.usage = parsed.normalize();
                }
                self.terminal = true;
                self.complete();
            }
            "response.incomplete" => {
                let reason = value
                    .get("response")
                    .and_then(|response| response.get("incomplete_details"))
                    .and_then(|details| field_str(details, "reason"));
                if reason == Some("max_output_tokens") {
                    self.stop = StopReason::Length;
                }
                self.terminal = true;
                self.complete();
            }
            "response.failed" | "error" => {
                let message = value
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .and_then(|error| field_str(error, "message"))
                    .or_else(|| field_str(&value, "message"))
                    .unwrap_or("the response failed");
                self.terminal = true;
                self.fail(message);
            }
            _ => {}
        }
    }

    fn output_index(value: &Value, item: &Value) -> Option<u64> {
        value
            .get("output_index")
            .and_then(Value::as_u64)
            .or_else(|| item.get("output_index").and_then(Value::as_u64))
    }

    fn track_item(&mut self, value: &Value, item: &Value, done: bool) {
        let item_type = field_str(item, "type").unwrap_or_default();
        if item_type != "function_call" {
            return;
        }
        let index = Self::output_index(value, item)
            .or(self.last_tool)
            .unwrap_or_else(|| self.tools.keys().next_back().map_or(0, |last| last + 1));
        let tool = self.tools.entry(index).or_default();
        if let Some(call_id) = field_str(item, "call_id").or_else(|| field_str(item, "id"))
            && !call_id.is_empty()
        {
            tool.call_id = call_id.to_string();
        }
        if let Some(name) = field_str(item, "name")
            && !name.is_empty()
        {
            tool.name = name.to_string();
        }
        if let Some(arguments) = field_str(item, "arguments")
            && !arguments.is_empty()
        {
            tool.arguments = arguments.to_string();
        }
        if done {
            tool.done = true;
        }
        self.last_tool = Some(index);
    }

    fn argument_index(&self, value: &Value) -> Option<u64> {
        value
            .get("output_index")
            .and_then(Value::as_u64)
            .or(self.last_tool)
    }

    fn push_arguments(&mut self, value: &Value, delta: &str) {
        if let Some(index) = self.argument_index(value)
            && let Some(tool) = self.tools.get_mut(&index)
        {
            tool.arguments.push_str(delta);
        }
    }

    fn set_arguments(&mut self, value: &Value, arguments: &str) {
        if let Some(index) = self.argument_index(value)
            && let Some(tool) = self.tools.get_mut(&index)
        {
            tool.arguments = arguments.to_string();
        }
    }

    fn complete(&mut self) {
        if self.finished {
            return;
        }
        let had_tools = !self.tools.is_empty();
        self.pending.extend(self.partial.close());
        for tool in std::mem::take(&mut self.tools).into_values() {
            let events = self
                .partial
                .add_tool_call(&tool.call_id, &tool.name, &tool.arguments);
            self.pending.extend(events);
        }
        let stop = match self.stop {
            StopReason::Length => StopReason::Length,
            _ if had_tools => StopReason::ToolUse,
            _ => StopReason::Stop,
        };
        let event = self.partial.finish(self.usage, stop, None);
        self.pending.push_back(event);
        self.finished = true;
    }

    fn fail(&mut self, message: &str) {
        self.terminal = true;
        let event = self.partial.fail(message);
        self.pending.push_back(event);
        self.finished = true;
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
            api_format: ApiFormat::OpenAiResponses,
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

    fn sse(kind: &str, payload: Value) -> SseEvent {
        let mut data = payload;
        data["type"] = Value::String(kind.to_string());
        SseEvent {
            event: kind.to_string(),
            data: data.to_string(),
        }
    }

    fn template() -> AssistantMessage {
        AssistantMessage::pending(
            ApiFormat::OpenAiResponses,
            ProviderId::new("command-code"),
            "recursive/flint-v1.0:free",
            ThinkingLevel::Off,
        )
    }

    async fn decode(events: Vec<SseEvent>) -> Vec<ProviderEvent> {
        let stream_of_events = futures::stream::iter(events.into_iter().map(Ok));
        stream(Box::pin(stream_of_events), template())
            .collect()
            .await
    }

    #[tokio::test]
    async fn decoder_maps_reasoning_text_and_usage() {
        let events = vec![
            sse("response.created", json!({"response": {"id": "gen_1"}})),
            sse(
                "response.output_item.added",
                json!({"output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
            ),
            sse("response.reasoning.delta", json!({"delta": "thinking"})),
            sse(
                "response.output_item.added",
                json!({"output_index": 1, "item": {"type": "message", "id": "msg_1"}}),
            ),
            sse("response.output_text.delta", json!({"delta": "HARNESS"})),
            sse("response.output_text.delta", json!({"delta": "_OK"})),
            sse(
                "response.completed",
                json!({"response": {"usage": {
                    "input_tokens": 10,
                    "output_tokens": 47,
                    "total_tokens": 57,
                    "input_tokens_details": {"cached_tokens": 0},
                    "output_tokens_details": {"reasoning_tokens": 0}
                }}}),
            ),
        ];
        let collected = decode(events).await;
        let message = collected
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Done { message } => Some(message.clone()),
                _ => None,
            })
            .expect("done");
        assert_eq!(message.text_content(), "HARNESS_OK");
        assert_eq!(message.thinking_content(), "thinking");
        assert_eq!(message.usage.input, 10);
        assert_eq!(message.usage.output, 47);
        assert_eq!(message.usage.cache_write, None);
    }

    #[tokio::test]
    async fn decoder_assembles_function_calls() {
        let events = vec![
            sse(
                "response.output_item.added",
                json!({"output_index": 0, "item": {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_time",
                    "arguments": ""
                }}),
            ),
            sse(
                "response.function_call_arguments.delta",
                json!({"delta": "{\"tz\":"}),
            ),
            sse(
                "response.function_call_arguments.delta",
                json!({"delta": "\"UTC\"}"}),
            ),
            sse(
                "response.output_item.done",
                json!({"output_index": 0, "item": {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "get_time",
                    "arguments": "{\"tz\":\"UTC\"}"
                }}),
            ),
            sse(
                "response.completed",
                json!({"response": {"usage": {
                    "input_tokens": 5,
                    "output_tokens": 2,
                    "total_tokens": 7
                }}}),
            ),
        ];
        let collected = decode(events).await;
        let call = collected
            .iter()
            .find_map(|event| match event {
                ProviderEvent::ToolCallEnd { tool_call, .. } => Some(tool_call.clone()),
                _ => None,
            })
            .expect("tool call");
        assert_eq!(call.id, "call_1");
        assert_eq!(call.arguments, json!({"tz": "UTC"}));
    }

    #[tokio::test]
    async fn failed_response_is_reported() {
        let events = vec![sse(
            "response.failed",
            json!({"response": {"error": {"message": "upstream refused"}}}),
        )];
        let collected = decode(events).await;
        match collected.last() {
            Some(ProviderEvent::Error { message }) => {
                assert_eq!(message.error_message.as_deref(), Some("upstream refused"));
            }
            other => panic!("expected an error event, got {other:?}"),
        }
    }

    #[test]
    fn body_puts_the_prompt_in_instructions_and_tools_at_top_level() {
        let request = CompletionRequest {
            model: model(),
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
        let payload = body(&request, true);
        assert_eq!(payload["instructions"], "be terse");
        assert_eq!(payload["input"][0]["role"], "user");
        assert_eq!(payload["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(payload["tools"][0]["name"], "get_time");
        assert!(payload.get("store").is_none(), "no undocumented parameter");
    }
}
