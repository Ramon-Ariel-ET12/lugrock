//! Compares the length-walk token estimate with the JSON-size definition it
//! replaced. The numbers this prints are recorded in
//! `docs/benchmarks/estimate-tokens.md`.

use harness_core::api::{
    ApiFormat, AssistantMessage, Content, Message, ProviderId, TextContent, ThinkingLevel,
    ToolDeclaration, UserMessage, estimate_tokens, message_tokens,
};

fn corpus() -> (Vec<Message>, Vec<ToolDeclaration>) {
    let long = "x".repeat(400);
    let short = "short".to_string();
    let unicode = "日本語のテキスト".repeat(20);
    let mut messages = vec![Message::System(harness_core::api::SystemMessage::text(
        "You are a helpful assistant.",
        0,
    ))];
    for (index, body) in [&long, &short, &unicode, &long, &short]
        .into_iter()
        .cycle()
        .take(1000)
        .enumerate()
    {
        messages.push(Message::User(UserMessage::text(
            format!("{index}: {body}"),
            0,
        )));
        let mut assistant = AssistantMessage::pending(
            ApiFormat::OpenAiChatCompletions,
            ProviderId::new("p"),
            "m",
            ThinkingLevel::Off,
        );
        assistant
            .content
            .push(Content::Text(TextContent::new(body.clone())));
        if index % 3 == 0 {
            assistant
                .content
                .push(Content::ToolCall(harness_core::api::ToolCall::new(
                    "call_1",
                    "bash",
                    serde_json::json!({"command": "ls -la", "n": index}),
                )));
            messages.push(Message::Assistant(assistant));
            messages.push(Message::ToolResult(harness_core::api::ToolResultMessage {
                tool_call_id: "call_1".into(),
                tool_name: "bash".into(),
                content: vec![Content::Text(TextContent::new(body.clone()))],
                details: None,
                usage: None,
                is_error: false,
                duration_ms: None,
                timestamp: 0,
            }));
        } else {
            messages.push(Message::Assistant(assistant));
        }
    }
    let tools = (0..20)
        .map(|index| ToolDeclaration {
            name: format!("tool_{index}"),
            description: long.clone(),
            parameters: serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}}),
        })
        .collect();
    (messages, tools)
}

/// The definition the walk replaced: one token per four JSON bytes.
fn json_tokens(messages: &[Message], tools: &[ToolDeclaration]) -> u64 {
    let mut total = 0;
    for message in messages {
        let bytes = serde_json::to_vec(message).map_or(0, |bytes| bytes.len()) as u64;
        total += bytes.div_ceil(4) + harness_core::api::MESSAGE_OVERHEAD_TOKENS;
    }
    if !tools.is_empty() {
        let bytes = serde_json::to_vec(tools).map_or(0, |bytes| bytes.len());
        total += (bytes as u64).div_ceil(4);
    }
    total
}

fn main() {
    let (messages, tools) = corpus();
    let bytes: usize = messages
        .iter()
        .map(|message| serde_json::to_vec(message).map_or(0, |bytes| bytes.len()))
        .sum();
    println!("messages: {} · {bytes} JSON bytes", messages.len());

    let mut walked = 0;
    let started = std::time::Instant::now();
    for _ in 0..50 {
        walked = estimate_tokens(&messages, &tools);
    }
    println!(
        "walk: {walked} tokens, {:?} per call",
        started.elapsed() / 50
    );

    let mut json = 0;
    let started = std::time::Instant::now();
    for _ in 0..50 {
        json = json_tokens(&messages, &tools);
    }
    println!("json: {json} tokens, {:?} per call", started.elapsed() / 50);
    // Integer arithmetic: whole percent plus per-mille, so no float cast is
    // needed to report the ratio.
    println!(
        "walk / json = {}.{:03}",
        walked / json,
        walked % json * 1000 / json
    );
    assert!(
        walked >= json,
        "the walk must not under-count: {walked} < {json}"
    );

    // Every individual message must stay on the conservative side too, so a
    // transcript cannot hide an under-count in an average.
    for (index, message) in messages.iter().enumerate() {
        let bytes = serde_json::to_vec(message).map_or(0, |bytes| bytes.len()) as u64;
        let json = bytes.div_ceil(4) + harness_core::api::MESSAGE_OVERHEAD_TOKENS;
        let walked = message_tokens(message);
        assert!(
            walked >= json,
            "message {index} under-counts: {walked} < {json}"
        );
    }
    println!("every message is conservative");
}
