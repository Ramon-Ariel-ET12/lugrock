//! Streaming state, usage accounting, and context metrics.

mod support;

use std::time::Duration;

use harness_core::api::FrontendApi;
use harness_core::api::{AgentEvent, AgentStatus, HarnessEvent, Usage};

use support::{TurnScript, start, start_default, wait_until};

#[tokio::test]
async fn streaming_message_tracks_partials_and_clears_at_the_end() {
    let ready = start_default(vec![TurnScript::text(&["HARNESS", "_OK"])]).await;

    let mut seen_lengths = Vec::new();
    ready.prompt("go").await;
    // Observe the live state while the scripted deltas are delivered.
    for _ in 0..3 {
        let snapshot = ready.harness.snapshot();
        if let Some(partial) = snapshot.streaming_message {
            seen_lengths.push(partial.text_content());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    ready.finish().await;

    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.status, AgentStatus::Idle);
    assert!(snapshot.streaming_message.is_none());
    let assistant = ready.assistant_messages().pop().expect("assistant message");
    assert_eq!(assistant.text_content(), "HARNESS_OK");
    assert_eq!(assistant.stop_reason, harness_core::api::StopReason::Stop);
    for text in seen_lengths {
        assert!(
            "HARNESS_OK".starts_with(&text),
            "partial `{text}` must be a prefix of the final text"
        );
    }
}

#[tokio::test]
async fn reasoning_chunks_arrive_as_thinking_content() {
    let ready = start_default(vec![TurnScript::thinking(&["think", "ing"], &["answer"])]).await;
    ready.prompt("go").await;
    ready.finish().await;

    let assistant = ready.assistant_messages().pop().expect("assistant message");
    assert_eq!(assistant.thinking_content(), "thinking");
    assert_eq!(assistant.text_content(), "answer");

    let thinking_events = ready
        .log
        .agent_events()
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::MessageUpdate {
                    event: harness_core::api::ProviderEvent::BlockDelta {
                        kind: harness_core::api::BlockKind::Thinking,
                        ..
                    },
                    ..
                }
            )
        })
        .count();
    assert_eq!(thinking_events, 2);
}

#[tokio::test]
async fn usage_accumulates_and_context_uses_the_last_response() {
    let ready = start(
        vec![
            TurnScript::text(&["one"]).usage(Usage::new(100, 20, 120)),
            TurnScript::text(&["two"]).usage(Usage::new(150, 30, 180)),
        ],
        |_| {},
    )
    .await;

    ready.prompt("first").await;
    ready.finish().await;
    ready.handle.wait_for_idle().await;

    let after_first = ready.harness.snapshot();
    assert_eq!(after_first.usage.input, 100);
    assert_eq!(after_first.usage.output, 20);
    assert_eq!(after_first.context.tokens, Some(120));
    let window = after_first
        .model
        .as_ref()
        .map_or(0, |model| model.context_window);
    assert!(window > 0, "the model publishes a window");
    let window = u32::try_from(window).expect("a context window fits in u32");
    let expected = 120.0 / f64::from(window) * 100.0;
    assert!(
        (after_first.context.percent.expect("window known") - expected).abs() < 1e-6,
        "120 of {window} tokens"
    );

    ready.prompt("second").await;
    ready.handle.wait_for_idle().await;

    let after_second = ready.harness.snapshot();
    assert_eq!(after_second.usage.input, 250);
    assert_eq!(after_second.usage.output, 50);
    assert_eq!(after_second.usage.total_tokens, 300);
    assert_eq!(
        after_second.context.tokens,
        Some(180),
        "context reflects the latest response, not the sum"
    );
    assert!(
        after_second.usage.cost.is_none(),
        "an unpriced model must not report a cost"
    );
}

#[tokio::test]
async fn priced_model_produces_an_estimate() {
    let ready = start(
        vec![TurnScript::text(&["ok"]).usage(Usage::new(1_000_000, 500_000, 1_500_000))],
        |_| {},
    )
    .await;
    ready
        .handle
        .set_model(harness_core::api::ModelId::new("mock", "priced"))
        .await
        .expect("priced model");
    ready.prompt("go").await;
    ready.finish().await;

    let cost = ready.harness.snapshot().usage.cost.expect("priced");
    assert!((cost.input - 1.0).abs() < 1e-9);
    assert!((cost.output - 1.0).abs() < 1e-9);
    assert!((cost.total - 2.0).abs() < 1e-9);
}

#[tokio::test]
async fn pending_tool_calls_are_visible_while_tools_run() {
    let ready = start(
        vec![
            TurnScript::tools(vec![support::simple_call("call-1", "slow")]),
            TurnScript::text(&["done"]),
        ],
        |config| {
            config.tools = vec![support::sleeper(
                "slow",
                Duration::from_millis(80),
                "slow done",
            )];
        },
    )
    .await;

    ready.prompt("go").await;
    wait_until(&ready.handle, Duration::from_secs(2), |snapshot| {
        snapshot.status == AgentStatus::ExecutingTools
    })
    .await;

    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.pending_tool_calls.len(), 1);
    assert_eq!(snapshot.pending_tool_calls[0].tool_name, "slow");

    ready.finish().await;
    assert!(ready.harness.snapshot().pending_tool_calls.is_empty());

    let tool_end = ready
        .log
        .agent_events()
        .into_iter()
        .find_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                duration_ms,
                is_error,
                ..
            } => Some((duration_ms, is_error)),
            _ => None,
        })
        .expect("tool end event");
    assert!(!tool_end.1);
    assert!(tool_end.0.unwrap_or(0) >= 50, "duration is measured");
}

#[tokio::test]
async fn update_events_are_delivered_before_tool_end() {
    let ready = start(
        vec![
            TurnScript::tools(vec![support::simple_call("call-1", "streamy")]),
            TurnScript::text(&["done"]),
        ],
        |config| {
            config.tools = vec![support::streaming_tool("streamy", &["one", "two"])];
        },
    )
    .await;
    ready.prompt("go").await;
    let events = ready.finish().await;

    let names = support::event_names(&events);
    let update_index = names
        .iter()
        .position(|name| name == "tool_update:streamy")
        .expect("update events");
    let update_count = names
        .iter()
        .filter(|name| *name == "tool_update:streamy")
        .count();
    let end_index = names
        .iter()
        .position(|name| name == "tool_end:streamy")
        .expect("tool end");
    assert_eq!(update_count, 2);
    assert!(update_index < end_index);

    let partials: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            HarnessEvent::Agent(AgentEvent::ToolExecutionUpdate { partial, .. }) => {
                Some(partial.text_content())
            }
            _ => None,
        })
        .collect();
    assert_eq!(partials, vec!["one".to_string(), "two".to_string()]);
}
