//! The harness is fully usable with no extensions installed.

use harness_core::api::{AgentStatus, HarnessError};
use harness_core::{Harness, HarnessConfig};

#[tokio::test]
async fn a_bare_harness_builds_runs_and_shuts_down() {
    let harness = Harness::builder(HarnessConfig::default())
        .build()
        .await
        .expect("no extension is required");
    assert!(harness.extensions().is_empty());
    assert!(harness.frontends().is_empty());
    assert!(harness.registry().is_empty());
    assert_eq!(harness.snapshot().status, AgentStatus::Idle);

    // No provider, so a prompt is rejected with a precise error, not a panic.
    assert!(matches!(
        harness.prompt("hello").await,
        Err(HarnessError::NoModel)
    ));

    // No frontend means run() has nothing to await.
    harness.run().await.expect("run without frontends");
    harness.shutdown().await;
    assert_eq!(harness.snapshot().status, AgentStatus::Idle);
}

#[tokio::test]
async fn events_are_observable_without_any_extension() {
    let harness = Harness::builder(HarnessConfig::default())
        .build()
        .await
        .expect("build");
    let mut subscription = harness.subscribe_with_replay();
    harness.prompt("hello").await.expect_err("no model");
    // Replay contains no extension lifecycle events, and no stray agent events.
    assert!(subscription.try_recv().is_none());

    // The bus still delivers when something happens.
    harness
        .agent()
        .dispatch_extension(harness_core::api::ExtensionEvent {
            extension_id: "none".into(),
            kind: harness_core::api::ExtensionEventKind::Active,
            stage: harness_core::api::ExtensionStage::Active,
            detail: None,
        })
        .await;
    let envelope = subscription.recv().await.expect("event");
    assert_eq!(envelope.seq, 1);
}
