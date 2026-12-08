//! A run that panics must release the runtime.
//!
//! The scripted provider panics inside `stream()`, which is what a bug in an
//! extension's provider does. The run task catches it, reports it through the
//! event stream, and clears the streaming flag, the active run and the idle
//! signal — a harness that stayed "running" would refuse every later prompt.

mod support;

use harness_core::HarnessConfig;
use harness_core::api::AgentStatus;
use support::{TurnScript, start};

#[tokio::test]
async fn a_panicking_run_releases_the_runtime() {
    let harness = start(
        vec![TurnScript::panicking(), TurnScript::text(&["recovered"])],
        |config: &mut HarnessConfig| {
            config.compaction.enabled = false;
        },
    )
    .await;

    harness.prompt("boom").await;
    harness.finish().await;
    let status = harness.harness.snapshot().status;
    assert_ne!(
        status,
        AgentStatus::Streaming,
        "a panic must not leave the runtime believing a run is live"
    );

    // The idle signal and the active slot are both released: a second prompt
    // starts and answers normally.
    harness.prompt("again").await;
    harness.finish().await;
    let messages = &harness.harness.snapshot().messages;
    assert!(
        messages.iter().any(|message| matches!(
            message,
            harness_core::api::Message::Assistant(assistant)
                if assistant.text_content().contains("recovered")
        )),
        "the session is usable after the panic"
    );
    harness.harness.shutdown().await;
}
