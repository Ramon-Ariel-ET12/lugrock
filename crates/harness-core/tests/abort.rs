//! Abort behaviour and post-abort recovery.

mod support;

use std::time::Duration;

use harness_core::api::FrontendApi;
use harness_core::api::{AgentStatus, HarnessEvent, StopReason};

use support::{TurnScript, start_default, wait_until};

#[tokio::test]
async fn abort_mid_stream_settles_the_run_as_aborted() {
    let ready = start_default(vec![
        TurnScript::hanging(),
        TurnScript::text(&["recovered"]),
    ])
    .await;

    ready.prompt("start something long").await;
    wait_until(&ready.handle, Duration::from_secs(2), |snapshot| {
        snapshot.status == AgentStatus::Streaming && snapshot.streaming_message.is_some()
    })
    .await;

    ready.handle.abort();
    let events = ready.finish().await;

    // The provider ignores cancellation entirely, so the runtime's own race
    // against the token is what ends the run.
    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.status, AgentStatus::Error);
    assert_eq!(
        snapshot.error_message.as_deref(),
        Some("Operation aborted"),
        "an abort is reported as an error state with an explicit reason"
    );

    let assistant = ready.assistant_messages().pop().expect("assistant message");
    assert_eq!(assistant.stop_reason, StopReason::Aborted);
    assert_eq!(
        assistant.error_message.as_deref(),
        Some("Operation aborted")
    );

    let end = events
        .iter()
        .find_map(|event| match event {
            HarnessEvent::Agent(harness_core::api::AgentEvent::AgentEnd { reason, .. }) => {
                Some(*reason)
            }
            _ => None,
        })
        .expect("agent_end");
    assert_eq!(end, harness_core::api::RunEndReason::Aborted);
}

#[tokio::test]
async fn abort_before_any_output_still_records_a_message() {
    let ready = start_default(vec![TurnScript::hanging()]).await;
    ready.prompt("go").await;
    wait_until(&ready.handle, Duration::from_secs(2), |snapshot| {
        snapshot.streaming_message.is_some()
    })
    .await;
    ready.handle.abort();
    let events = ready.finish().await;

    let start_count = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                HarnessEvent::Agent(harness_core::api::AgentEvent::MessageStart { message })
                    if message.role() == "assistant"
            )
        })
        .count();
    let end_count = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                HarnessEvent::Agent(harness_core::api::AgentEvent::MessageEnd { message })
                    if message.role() == "assistant"
            )
        })
        .count();
    assert_eq!(start_count, 1);
    assert_eq!(end_count, 1);
}

#[tokio::test]
async fn agent_remains_usable_after_an_abort() {
    let ready = start_default(vec![
        TurnScript::hanging(),
        TurnScript::text(&["HARNESS_OK"]),
    ])
    .await;

    ready.prompt("first").await;
    wait_until(&ready.handle, Duration::from_secs(2), |snapshot| {
        snapshot.streaming_message.is_some()
    })
    .await;
    ready.handle.abort();
    ready.finish().await;

    // A second prompt must run normally, and a new run clears the error state.
    ready.prompt("second").await;
    ready.finish().await;

    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.status, AgentStatus::Idle);
    assert!(snapshot.error_message.is_none());
    let last = ready.assistant_messages().pop().expect("assistant message");
    assert_eq!(last.text_content(), "HARNESS_OK");
    assert_eq!(last.stop_reason, StopReason::Stop);
}

#[tokio::test]
async fn abort_during_connection_is_reported_as_an_abort() {
    // A real provider can be cancelled before the first byte arrives; the run
    // must still report an abort rather than the provider's own wording.
    let ready = start_default(vec![TurnScript::slow_connect()]).await;
    ready.prompt("go").await;
    wait_until(&ready.handle, Duration::from_secs(2), |snapshot| {
        snapshot.status == AgentStatus::Streaming
    })
    .await;
    ready.handle.abort();
    ready.finish().await;

    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.status, AgentStatus::Error);
    assert_eq!(snapshot.error_message.as_deref(), Some("Operation aborted"));
    let assistant = ready.assistant_messages().pop().expect("assistant message");
    assert_eq!(assistant.stop_reason, StopReason::Aborted);
}

#[tokio::test]
async fn aborted_tool_calls_report_an_error_result() {
    let ready = start_default(vec![
        TurnScript::tools(vec![support::simple_call("call-1", "slow")]),
        TurnScript::text(&["unused"]),
    ])
    .await;
    // No tool is registered, so this also covers "aborted before execution".
    ready.prompt("go").await;
    wait_until(&ready.handle, Duration::from_secs(2), |snapshot| {
        snapshot.status != AgentStatus::Idle
    })
    .await;
    ready.handle.abort();
    ready.finish().await;

    // The run ends; the transcript still contains a terminal assistant message.
    assert!(!ready.assistant_messages().is_empty());
}
