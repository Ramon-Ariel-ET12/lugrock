//! Steering and follow-up queues, including both drain modes.

mod support;

use harness_core::api::FrontendApi;
use harness_core::api::{HarnessError, Message, QueueMode};

use support::{TestTool, TurnScript, start, start_default};

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(Message::as_user)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|content| content.as_text())
                .collect::<String>()
        })
        .collect()
}

#[tokio::test]
async fn steering_queued_before_a_run_is_injected_before_the_request() {
    let ready = start_default(vec![TurnScript::text(&["ok"])]).await;
    ready
        .handle
        .steer("steer me".to_string())
        .expect("queue steering");
    ready.prompt("prompt").await;
    ready.finish().await;

    let transcript = ready.harness.snapshot().messages.clone();
    // Pi appends the prompt batch first and polls steering at the top of the
    // loop, so the request carries the prompt and then the queued message.
    assert_eq!(
        user_texts(&transcript),
        vec!["prompt".to_string(), "steer me".to_string()],
        "queued steering is injected before the first request"
    );
}

#[tokio::test]
async fn one_at_a_time_steering_injects_one_message_per_turn() {
    let ready = start(
        vec![
            TurnScript::tools(vec![support::simple_call("call-1", "echo")]),
            TurnScript::text(&["second"]),
            TurnScript::text(&["third"]),
        ],
        |config| {
            config.tools = vec![TestTool::text("echo", "pong")];
            config.steering_mode = QueueMode::OneAtATime;
        },
    )
    .await;

    ready.handle.steer("steer one".to_string()).expect("queue");
    ready.handle.steer("steer two".to_string()).expect("queue");
    ready.prompt("prompt").await;
    ready.finish().await;

    let transcript = ready.harness.snapshot().messages.clone();
    let texts = user_texts(&transcript);
    assert_eq!(texts, vec!["prompt", "steer one", "steer two"]);
    assert_eq!(
        ready.harness.snapshot().queues.steering,
        0,
        "both messages were drained"
    );
}

#[tokio::test]
async fn all_mode_drains_every_steering_message_at_once() {
    let ready = start(
        vec![
            TurnScript::tools(vec![support::simple_call("call-1", "echo")]),
            TurnScript::text(&["second"]),
        ],
        |config| {
            config.tools = vec![TestTool::text("echo", "pong")];
            config.steering_mode = QueueMode::All;
        },
    )
    .await;

    ready.handle.steer("steer one".to_string()).expect("queue");
    ready.handle.steer("steer two".to_string()).expect("queue");
    ready.prompt("prompt").await;
    ready.finish().await;

    let counts = ready
        .provider
        .requests()
        .iter()
        .map(|request| user_texts(&request.messages))
        .collect::<Vec<_>>();
    // Both steers are injected at the same drain point, before the first request.
    assert_eq!(counts.len(), 2);
    assert_eq!(counts[0], vec!["prompt", "steer one", "steer two"]);
    assert_eq!(counts[1], vec!["prompt", "steer one", "steer two"]);
}

#[tokio::test]
async fn follow_ups_run_after_the_agent_would_stop() {
    let ready = start_default(vec![
        TurnScript::text(&["first answer"]),
        TurnScript::text(&["follow up answer"]),
    ])
    .await;

    ready.handle.follow_up("and then?".to_string());
    ready.prompt("question").await;
    let events = ready.finish().await;

    let transcript = ready.harness.snapshot().messages.clone();
    let texts = user_texts(&transcript);
    assert_eq!(texts, vec!["question".to_string(), "and then?".to_string()]);

    let turns = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                harness_core::api::HarnessEvent::Agent(
                    harness_core::api::AgentEvent::TurnStart { .. }
                )
            )
        })
        .count();
    assert_eq!(turns, 2);
    let assistant = ready.assistant_messages();
    assert_eq!(
        assistant
            .last()
            .map(harness_core::api::AssistantMessage::text_content),
        Some("follow up answer".to_string())
    );
}

#[tokio::test]
async fn clearing_queues_drops_pending_messages() {
    let ready = start_default(vec![TurnScript::text(&["ok"])]).await;
    ready.handle.follow_up("drop me".to_string());
    ready
        .handle
        .steer("drop me too".to_string())
        .expect("queue");
    assert_eq!(ready.harness.snapshot().queues.steering, 1);
    assert_eq!(ready.harness.snapshot().queues.follow_up, 1);

    ready.handle.clear_all_queues();
    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.queues.steering, 0);
    assert_eq!(snapshot.queues.follow_up, 0);

    ready.prompt("only me").await;
    ready.finish().await;
    let transcript = ready.harness.snapshot().messages.clone();
    assert_eq!(user_texts(&transcript), vec!["only me".to_string()]);
}

#[tokio::test]
async fn continue_from_an_assistant_tail_uses_queued_steering() {
    let ready = start_default(vec![
        TurnScript::text(&["first"]),
        TurnScript::text(&["second"]),
    ])
    .await;
    ready.prompt("go").await;
    ready.finish().await;
    assert_eq!(
        ready.harness.snapshot().messages.last().map(Message::role),
        Some("assistant")
    );

    ready
        .handle
        .steer("continue please".to_string())
        .expect("queue");
    ready.handle.continue_run().await.expect("continue");
    ready.finish().await;

    let transcript = ready.harness.snapshot().messages.clone();
    assert_eq!(
        user_texts(&transcript),
        vec!["go".to_string(), "continue please".to_string()]
    );
}

#[tokio::test]
async fn continue_requires_something_to_continue() {
    let ready = start_default(vec![TurnScript::text(&["never"])]).await;
    assert!(matches!(
        ready.handle.continue_run().await,
        Err(HarnessError::NothingToContinue)
    ));
}

#[tokio::test]
async fn continue_from_an_assistant_tail_without_queues_is_rejected() {
    let ready = start_default(vec![TurnScript::text(&["only"])]).await;
    ready.prompt("go").await;
    ready.finish().await;
    assert!(matches!(
        ready.handle.continue_run().await,
        Err(HarnessError::ContinueFromAssistant)
    ));
}

#[tokio::test]
async fn a_second_prompt_while_running_is_rejected() {
    let ready = start_default(vec![TurnScript::hanging(), TurnScript::text(&["ok"])]).await;
    ready.prompt("first").await;
    let second = ready.handle.prompt("second".to_string()).await;
    assert!(matches!(second, Err(HarnessError::AlreadyRunning)));
    ready.handle.abort();
    ready.finish().await;
}

#[tokio::test]
async fn steering_while_idle_is_held_for_the_next_run() {
    let ready = start_default(vec![TurnScript::text(&["ok"])]).await;
    ready.handle.steer("held".to_string()).expect("queue");
    assert_eq!(ready.harness.snapshot().queues.steering, 1);

    ready.prompt("now").await;
    ready.finish().await;

    let transcript = ready.harness.snapshot().messages.clone();
    assert_eq!(
        user_texts(&transcript),
        vec!["now".to_string(), "held".to_string()]
    );
}

#[tokio::test]
async fn empty_steering_messages_are_rejected() {
    let ready = start_default(vec![]).await;
    assert!(matches!(
        ready.handle.steer("   ".to_string()),
        Err(HarnessError::Message(_))
    ));
}
