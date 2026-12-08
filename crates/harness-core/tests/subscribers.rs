//! Multiple subscribers, ordering, cleanup, replay.

mod support;

use harness_core::api::HarnessEvent;

use support::{EventLog, TurnScript, start_default};

#[tokio::test]
async fn every_subscriber_observes_the_same_order() {
    let ready = start_default(vec![TurnScript::text(&["a", "b"])]).await;
    let second = EventLog::spawn(ready.harness.subscribe());

    ready.prompt("go").await;
    ready.finish().await;
    second.wait_for_agent_end().await;

    let first_names = support::event_names(&ready.log.events());
    let second_names = support::event_names(&second.events());
    assert_eq!(first_names, second_names);
    assert!(!first_names.is_empty());
}

#[tokio::test]
async fn a_dropped_subscriber_is_removed() {
    let ready = start_default(vec![TurnScript::text(&["ok"])]).await;
    {
        let _temporary = ready.harness.subscribe();
        assert_eq!(ready.harness.agent().bus().subscriber_count(), 2);
    }
    ready.prompt("go").await;
    ready.finish().await;
    assert_eq!(
        ready.harness.agent().bus().subscriber_count(),
        1,
        "only the collector is left"
    );
}

#[tokio::test]
async fn replay_includes_extension_lifecycle_events() {
    let ready = start_default(vec![TurnScript::text(&["ok"])]).await;
    let replayed = EventLog::spawn(ready.harness.subscribe_with_replay());
    ready.prompt("go").await;
    ready.finish().await;
    replayed.wait_for_agent_end().await;

    let extension_events = replayed
        .events()
        .into_iter()
        .filter(|event| matches!(event, HarnessEvent::Extension(_)))
        .count();
    assert!(
        extension_events >= 5,
        "a late subscriber still sees discovery, loading, initialization, registration and active, got {extension_events}"
    );
}

#[tokio::test]
async fn a_slow_subscriber_slows_the_run_without_losing_events() {
    // A tiny channel capacity forces backpressure on every emit.
    let ready = support::start(vec![TurnScript::text(&["x", "y", "z"])], |config| {
        config.event_capacity = 1;
    })
    .await;
    let slow = ready.harness.subscribe();

    ready.prompt("go").await;
    // Do not read immediately: the emitter must wait rather than drop.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let collected = EventLog::spawn(slow);
    ready.finish().await;
    collected.wait_for_agent_end().await;

    let names = support::event_names(&collected.events());
    assert_eq!(names.first().map(String::as_str), Some("agent_start"));
    assert_eq!(names.last().map(String::as_str), Some("agent_end"));
    assert!(
        names.len() >= 9,
        "no lifecycle event may be dropped, got {names:?}"
    );
}
