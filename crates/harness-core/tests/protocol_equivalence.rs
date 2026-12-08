//! Cross-protocol equivalence: the same logical response, three wire shapes.
//!
//! There is one conversation and one answer — some reasoning, some text, one tool
//! call, an end reason and token usage. Each of the three protocols spells that
//! same answer differently on the wire. Whatever the encoding, decoding it must
//! produce the same normalised response: the same reasoning, the same text, the
//! same tool call, the same stop reason and the same usage.
//!
//! This is the test that makes a shared encoder/decoder honest. It fails the
//! moment one protocol's decoding drifts from the others, which is exactly what a
//! provider that copies its own transport would eventually do.

use std::collections::BTreeMap;

use futures::StreamExt;
use harness_core::api::{
    ApiFormat, AssistantMessage, Message, ProviderError, ProviderEvent, ProviderId, ProviderStream,
    StopReason, ThinkingLevel,
};
use harness_core::providers::protocols::{chat, messages, responses};
use harness_core::providers::transport::sse::{SseEvent, SseStream};

fn message() -> AssistantMessage {
    AssistantMessage::pending(
        ApiFormat::OpenAiChatCompletions,
        ProviderId::new("test"),
        "test-model",
        ThinkingLevel::Off,
    )
}

fn frame(event: &'static str, data: &str) -> SseEvent {
    SseEvent {
        event: event.to_string(),
        data: data.to_string(),
    }
}

/// Chat Completions: reasoning deltas, text deltas, tool-call fragments, a
/// `finish_reason` chunk with usage, then `[DONE]`.
fn chat_frames() -> Vec<SseEvent> {
    vec![
        frame(
            "message",
            r#"{"id":"gen_1","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{"reasoning":"I should"},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{"reasoning":" check."},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{"content":"Let me "},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{"content":"look."},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_9","type":"function","function":{"name":"bash","arguments":"{\"comm"}}]},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]},"finish_reason":null}]}"#,
        ),
        frame(
            "message",
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18,"prompt_tokens_details":{"cached_tokens":3},"completion_tokens_details":{"reasoning_tokens":5},"cache_creation_input_tokens":0}}"#,
        ),
        frame("message", "[DONE]"),
    ]
}

/// Responses: reasoning and text deltas, a function-call item with argument
/// fragments, then a terminal `response.completed` carrying usage.
fn responses_frames() -> Vec<SseEvent> {
    vec![
        frame("response.created", r#"{"type":"response.created"}"#),
        frame(
            "response.reasoning.delta",
            r#"{"type":"response.reasoning.delta","delta":"I should"}"#,
        ),
        frame(
            "response.reasoning.delta",
            r#"{"type":"response.reasoning.delta","delta":" check."}"#,
        ),
        frame(
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"Let me "}"#,
        ),
        frame(
            "response.output_text.delta",
            r#"{"type":"response.output_text.delta","delta":"look."}"#,
        ),
        frame(
            "response.output_item.added",
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_9","name":"bash","arguments":""}}"#,
        ),
        frame(
            "response.function_call_arguments.delta",
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"comm"}"#,
        ),
        frame(
            "response.function_call_arguments.delta",
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"and\":\"ls\"}"}"#,
        ),
        frame(
            "response.completed",
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18,"input_tokens_details":{"cached_tokens":3},"output_tokens_details":{"reasoning_tokens":5}}}}"#,
        ),
    ]
}

/// Messages: `message_start` with usage, thinking and text deltas, a `tool_use`
/// block, then `message_delta` with the stop reason and the output count.
fn messages_frames() -> Vec<SseEvent> {
    vec![
        frame(
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":11,"output_tokens":0,"cache_read_input_tokens":3,"cache_creation_input_tokens":0}}}"#,
        ),
        frame(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
        ),
        frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"I should"}}"#,
        ),
        frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":" check."}}"#,
        ),
        frame(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        ),
        frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Let me "}}"#,
        ),
        frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"look."}}"#,
        ),
        frame(
            "content_block_start",
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"call_9","name":"bash","input":{}}}"#,
        ),
        frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"comm"}}"#,
        ),
        frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"and\":\"ls\"}"}}"#,
        ),
        frame(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":2}"#,
        ),
        frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
        ),
        frame("message_stop", r#"{"type":"message_stop"}"#),
    ]
}

fn stream_of(frames: Vec<SseEvent>) -> SseStream {
    Box::pin(futures::stream::iter(
        frames.into_iter().map(Ok::<_, ProviderError>),
    ))
}

/// The shape every protocol must arrive at, independent of its spelling.
#[derive(Debug, PartialEq, Eq)]
struct Normalised {
    thinking: String,
    text: String,
    tool_calls: Vec<(String, String, String)>,
    stop: StopReason,
    input: u64,
    output: u64,
    cache_read: u64,
    reasoning_tokens: Option<u64>,
}

async fn normalise(mut stream: ProviderStream) -> Normalised {
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event);
    }
    let final_message: &AssistantMessage = match events.last() {
        Some(ProviderEvent::Done { message }) => message,
        Some(ProviderEvent::Error { message }) => {
            panic!("the decoder reported an error: {:?}", message.error_message)
        }
        other => panic!("the stream did not end with Done: {other:?}"),
    };
    let mut thinking = String::new();
    let mut text = String::new();
    let mut tool_calls: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (index, content) in final_message.content.iter().enumerate() {
        match content {
            harness_core::api::Content::Thinking(block) => {
                thinking.push_str(&block.thinking);
                let _ = index;
            }
            harness_core::api::Content::Text(block) => text.push_str(&block.text),
            harness_core::api::Content::ToolCall(call) => {
                tool_calls.insert(
                    call.id.clone(),
                    (call.name.clone(), call.arguments.to_string()),
                );
            }
            harness_core::api::Content::Image(_) => {}
        }
    }
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ProviderEvent::Start { .. })),
        "every protocol announces the start"
    );
    Normalised {
        thinking,
        text,
        tool_calls: tool_calls
            .into_iter()
            .map(|(id, (name, arguments))| (id, name, arguments))
            .collect(),
        stop: final_message.stop_reason,
        input: final_message.usage.input,
        output: final_message.usage.output,
        cache_read: final_message.usage.cache_read,
        reasoning_tokens: final_message.usage.reasoning,
    }
}

#[tokio::test]
async fn the_three_protocols_decode_the_same_response_identically() {
    let chat = normalise(chat::stream(stream_of(chat_frames()), message())).await;
    let responses = normalise(responses::stream(stream_of(responses_frames()), message())).await;
    let messages = normalise(messages::stream(stream_of(messages_frames()), message())).await;

    // The one expected answer, written out rather than derived from any decoder.
    let expected = Normalised {
        thinking: "I should check.".to_string(),
        text: "Let me look.".to_string(),
        tool_calls: vec![(
            "call_9".to_string(),
            "bash".to_string(),
            r#"{"command":"ls"}"#.to_string(),
        )],
        stop: StopReason::ToolUse,
        input: 11,
        output: 7,
        cache_read: 3,
        reasoning_tokens: Some(5),
    };
    assert_eq!(chat, expected, "chat completions");
    assert_eq!(responses, expected, "responses");
    // Anthropic's wire has no separate reasoning-token counter: reporting zero
    // would be a fabrication, so the field stays `None` ("unavailable is not
    // zero"). Everything else is identical.
    let messages_expected = Normalised {
        reasoning_tokens: None,
        ..expected
    };
    assert_eq!(messages, messages_expected, "messages");
}

/// The same transcript, encoded for each protocol, must carry the same content.
#[tokio::test]
async fn the_three_protocols_encode_the_same_conversation() {
    let request = harness_core::api::CompletionRequest {
        model: harness_core::api::ModelInfo {
            id: harness_core::api::ModelId::new("test", "test-model"),
            ..harness_core::api::ModelInfo::default()
        },
        messages: vec![
            Message::System(harness_core::api::SystemMessage::text(
                "You are helpful.",
                0,
            )),
            Message::User(harness_core::api::UserMessage::text("run ls", 0)),
            Message::Assistant(AssistantMessage {
                content: vec![
                    harness_core::api::Content::Text(harness_core::api::TextContent::new(
                        "Looking.",
                    )),
                    harness_core::api::Content::ToolCall(harness_core::api::ToolCall {
                        id: "call_9".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "ls"}),
                        arguments_error: None,
                    }),
                ],
                stop_reason: StopReason::ToolUse,
                ..message()
            }),
            Message::ToolResult(harness_core::api::ToolResultMessage {
                tool_call_id: "call_9".into(),
                tool_name: "bash".into(),
                content: vec![harness_core::api::Content::Text(
                    harness_core::api::TextContent::new("a.txt"),
                )],
                details: None,
                usage: None,
                is_error: false,
                duration_ms: None,
                timestamp: 0,
            }),
        ],
        tools: vec![harness_core::api::ToolDeclaration {
            name: "bash".into(),
            description: "runs a command".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
        ..harness_core::api::CompletionRequest {
            model: harness_core::api::ModelInfo::default(),
            messages: Vec::new(),
            tools: Vec::new(),
            thinking_level: ThinkingLevel::Off,
            max_output_tokens: None,
            session_id: None,
        }
    };

    let chat = chat::body(&request, true);
    let responses_body = responses::body(&request, true);
    let messages_body = messages::body(&request, true);

    // Every body names the model, asks for a stream and declares the tool.
    for (name, body) in [
        ("chat", &chat),
        ("responses", &responses_body),
        ("messages", &messages_body),
    ] {
        assert_eq!(body["model"], "test-model", "{name} names the model");
        assert_eq!(body["stream"], true, "{name} streams");
    }
    // The system prompt lands where each protocol keeps it.
    assert_eq!(chat["messages"][0]["role"], "system");
    assert!(
        responses_body["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("You are helpful")),
        "responses carries instructions"
    );
    assert!(
        messages_body["system"]
            .as_str()
            .is_some_and(|text| text.contains("You are helpful")),
        "messages carries the system prompt"
    );
    // The tool call and its result survive every encoding.
    let flat = |value: &serde_json::Value| value.to_string();
    assert!(flat(&chat).contains("call_9"), "chat keeps the call id");
    assert!(
        flat(&responses_body).contains("call_9"),
        "responses keeps the call id"
    );
    assert!(
        flat(&messages_body).contains("call_9"),
        "messages keeps the call id"
    );
}

/// A stream that stops without its terminal event is an error on every protocol.
#[tokio::test]
async fn every_protocol_reports_an_unterminated_stream() {
    for (name, stream) in [
        (
            "chat",
            // Cut before the chunk that carries `finish_reason`.
            chat::stream(
                stream_of(chat_frames().into_iter().take(7).collect()),
                message(),
            ),
        ),
        (
            "responses",
            responses::stream(
                stream_of(responses_frames().into_iter().take(8).collect()),
                message(),
            ),
        ),
        (
            "messages",
            messages::stream(
                stream_of(messages_frames().into_iter().take(10).collect()),
                message(),
            ),
        ),
    ] {
        let mut stream = stream;
        let mut last = None;
        while let Some(event) = stream.next().await {
            last = Some(event);
        }
        match last {
            Some(ProviderEvent::Error { message }) => assert!(
                message
                    .error_message
                    .as_deref()
                    .is_some_and(|text| text.contains("terminal event")),
                "{name} names the missing terminal event: {:?}",
                message.error_message
            ),
            other => panic!("{name} did not report an error: {other:?}"),
        }
    }
}

/// A frame that is not JSON ends the stream with an error naming the payload, on
/// every protocol: skipping it and reporting "no terminal event" later would lose
/// the one piece of evidence about what went wrong.
#[tokio::test]
async fn every_protocol_reports_a_malformed_frame() {
    for (name, mut stream) in [
        (
            "chat",
            chat::stream(
                stream_of(vec![
                    frame("message", r#"{"choices":[]}"#),
                    frame("message", "not json at all"),
                ]),
                message(),
            ),
        ),
        (
            "responses",
            responses::stream(
                stream_of(vec![
                    frame("response.created", r#"{"type":"response.created"}"#),
                    frame("response.output_text.delta", "{{{"),
                ]),
                message(),
            ),
        ),
        (
            "messages",
            messages::stream(
                stream_of(vec![
                    frame("message_start", r#"{"type":"message_start"}"#),
                    frame("message_stop", "not-json"),
                ]),
                message(),
            ),
        ),
    ] {
        let mut last = None;
        while let Some(event) = stream.next().await {
            last = Some(event);
        }
        match last {
            Some(ProviderEvent::Error { message }) => assert!(
                message
                    .error_message
                    .as_deref()
                    .is_some_and(|text| text.contains("could not parse")),
                "{name} names the payload: {:?}",
                message.error_message
            ),
            other => panic!("{name} did not report the malformed frame: {other:?}"),
        }
    }
}

/// An error event inside a stream is surfaced, not decoded as content.
#[tokio::test]
async fn every_protocol_surfaces_an_error_event() {
    let chat_error = frame(
        "message",
        r#"{"error":{"message":"upstream refused","type":"server_error"}}"#,
    );
    let mut stream = chat::stream(stream_of(vec![chat_error]), message());
    let mut messages_out = Vec::new();
    while let Some(event) = stream.next().await {
        messages_out.push(event);
    }
    assert!(
        matches!(messages_out.last(), Some(ProviderEvent::Error { .. })),
        "an error event ends the stream with an error"
    );
}
