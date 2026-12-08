//! Event ordering, asserted against the sequences Pi documents.

mod support;

use harness_core::api::{AgentEvent, HarnessEvent};

use support::{TestTool, TurnScript, collapsed_event_names, simple_call, start_default};

#[tokio::test]
async fn plain_prompt_event_sequence() {
    let ready = start_default(vec![TurnScript::text(&["HARNESS", "_OK"])]).await;
    ready.prompt("Reply with exactly: HARNESS_OK").await;
    let events = ready.finish().await;

    let expected = [
        "agent_start",
        "turn_start",
        "message_start:user",
        "message_end:user",
        "message_start:assistant",
        "message_update",
        "message_end:assistant",
        "turn_end",
        "agent_end",
    ];
    assert_eq!(collapsed_event_names(&events), expected);
}

#[tokio::test]
async fn every_delta_updates_the_streaming_message() {
    let ready = start_default(vec![TurnScript::text(&["HARNESS", "_OK"])]).await;
    ready.prompt("go").await;
    let events = ready.finish().await;

    let updates = events
        .iter()
        .filter(|event| matches!(event, HarnessEvent::Agent(AgentEvent::MessageUpdate { .. })))
        .count();
    // one block start, two deltas, one block end
    assert_eq!(updates, 4);
}

#[tokio::test]
async fn tool_round_trip_event_sequence() {
    let ready = support::start(
        vec![
            TurnScript::tools(vec![simple_call("call-1", "echo")]),
            TurnScript::text(&["done"]),
        ],
        |config| config.tools = vec![TestTool::text("echo", "pong")],
    )
    .await;

    ready.prompt("use the tool").await;
    let events = ready.finish().await;

    let expected = [
        "agent_start",
        "turn_start",
        "message_start:user",
        "message_end:user",
        "message_start:assistant",
        "message_update",
        "message_end:assistant",
        "tool_start:echo",
        "tool_end:echo",
        "message_start:toolResult",
        "message_end:toolResult",
        "turn_end",
        "turn_start",
        "message_start:assistant",
        "message_update",
        "message_end:assistant",
        "turn_end",
        "agent_end",
    ];
    assert_eq!(collapsed_event_names(&events), expected);
}

#[tokio::test]
async fn turn_indices_increase_and_agent_end_is_last() {
    let ready = support::start(
        vec![
            TurnScript::tools(vec![simple_call("call-1", "echo")]),
            TurnScript::text(&["done"]),
        ],
        |config| config.tools = vec![TestTool::text("echo", "pong")],
    )
    .await;
    ready.prompt("go").await;
    let events = ready.finish().await;

    let mut starts = Vec::new();
    for event in &events {
        if let HarnessEvent::Agent(AgentEvent::TurnStart { turn_index }) = event {
            starts.push(*turn_index);
        }
    }
    assert_eq!(starts, vec![1, 2]);

    assert!(
        matches!(
            events.last(),
            Some(HarnessEvent::Agent(AgentEvent::AgentEnd { .. }))
        ),
        "agent_end must be the final event of a run"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, HarnessEvent::Agent(AgentEvent::AgentEnd { .. })))
            .count(),
        1,
        "exactly one agent_end per run"
    );
}

#[tokio::test]
async fn provider_failure_produces_a_complete_sequence() {
    let ready = support::start(
        vec![TurnScript::failing(
            harness_core::api::ProviderError::Auth {
                message: "bad key".into(),
            },
        )],
        |_| {},
    )
    .await;
    ready.prompt("hi").await;
    let events = ready.finish().await;

    let expected = [
        "agent_start",
        "turn_start",
        "message_start:user",
        "message_end:user",
        "message_start:assistant",
        "message_end:assistant",
        "turn_end",
        "agent_end",
    ];
    assert_eq!(collapsed_event_names(&events), expected);

    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.status, harness_core::api::AgentStatus::Error);
    assert!(
        snapshot
            .error_message
            .as_deref()
            .is_some_and(|error| error.contains("bad key"))
    );
}
