//! State initialisation and transitions, including the zero-extension case.

mod support;

use harness_core::api::FrontendApi;
use harness_core::api::{AgentStatus, Message};
use harness_core::{Harness, HarnessConfig};

use support::{MockProviderExtension, TestTool, TurnScript, simple_call, start};

#[tokio::test]
async fn harness_builds_and_runs_with_zero_extensions() {
    let harness = Harness::builder(HarnessConfig::default())
        .build()
        .await
        .expect("harness builds without extensions");

    let snapshot = harness.snapshot();
    assert_eq!(snapshot.status, AgentStatus::Idle);
    assert!(snapshot.model.is_none(), "no provider ⇒ no model");
    assert!(snapshot.tools.is_empty());
    assert!(snapshot.extensions.is_empty());
    assert_eq!(
        snapshot.system_prompt,
        std::sync::Arc::from(harness_core::DEFAULT_SYSTEM_PROMPT)
    );
    assert_eq!(
        snapshot.messages.len(),
        1,
        "only the leading system message"
    );

    assert!(harness.models().await.is_empty());
    assert!(matches!(
        harness.prompt("hello").await,
        Err(harness_core::api::HarnessError::NoModel)
    ));
    // No frontend registered: running is a successful no-op.
    harness.run().await.expect("nothing to run");
    harness.shutdown().await;
}

#[tokio::test]
async fn initial_state_seeds_prompt_tools_and_default_model() {
    let ready = start(vec![TurnScript::text(&["ok"])], |config| {
        config.system_prompt = "be terse".into();
        config.tools = vec![TestTool::text("echo", "hi")];
        config.thinking_level = harness_core::api::ThinkingLevel::Low;
    })
    .await;

    let snapshot = ready.harness.snapshot();
    assert_eq!(snapshot.system_prompt, std::sync::Arc::from("be terse"));
    assert_eq!(snapshot.tools.len(), 1);
    assert_eq!(snapshot.tools[0].name, "echo");
    assert_eq!(
        snapshot.thinking_level,
        harness_core::api::ThinkingLevel::Low
    );
    assert_eq!(
        snapshot.model.as_ref().map(|model| model.id.to_string()),
        Some("mock/main".to_string()),
        "provider default model wins over catalog order"
    );
    assert_eq!(snapshot.status, AgentStatus::Idle);
    assert_eq!(snapshot.usage.total_tokens, 0);
    assert_eq!(snapshot.context.tokens, None);
    assert!(snapshot.queues.steering == 0 && snapshot.queues.follow_up == 0);

    let leading = snapshot.messages.first().expect("leading system message");
    match leading {
        Message::System(system) => {
            assert_eq!(system.tools_added.len(), 1);
            assert_eq!(system.text_content(), "be terse");
        }
        other => panic!("expected a system message, got {}", other.role()),
    }

    assert_eq!(ready.harness.extensions().len(), 1);
    assert_eq!(ready.harness.extensions()[0].id, "mock-provider");
}

#[tokio::test]
async fn model_selection_goes_through_the_registry() {
    let ready = start(vec![], |_| {}).await;
    let models = ready.handle.models().await;
    assert_eq!(models.len(), 3, "every catalog model is visible");

    let selected = ready
        .handle
        .set_model(harness_core::api::ModelId::new("mock", "priced"))
        .await
        .expect("model exists");
    assert_eq!(selected.id.model, "priced");
    assert_eq!(selected.cost_class, harness_core::api::CostClass::Priced);
    assert_eq!(
        ready
            .harness
            .snapshot()
            .model
            .map(|model| model.id.model.clone())
            .as_deref(),
        Some("priced")
    );

    let missing = ready
        .handle
        .set_model(harness_core::api::ModelId::new("mock", "nope"))
        .await;
    assert!(matches!(
        missing,
        Err(harness_core::api::HarnessError::UnknownModel(_))
    ));
}

#[tokio::test]
async fn credits_are_reported_only_when_the_provider_has_them() {
    let ready = start(vec![], |_| {}).await;
    assert!(ready.handle.credits().await.is_none());
    assert!(ready.harness.snapshot().credits.is_none());

    let provider = support::MockProvider::with_credits(vec![], 12.5);
    let harness = harness_core::Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("build");
    let credits = harness
        .handle()
        .credits()
        .await
        .expect("provider reports credits");
    assert_eq!(credits.remaining, Some(12.5));
    assert_eq!(harness.snapshot().credits, Some(credits));
}

#[tokio::test]
async fn tool_loadout_change_is_announced_in_a_system_message() {
    let ready = start(vec![TurnScript::text(&["ok"])], |_| {}).await;
    // Adding a tool mid-run must be announced before the next request.
    ready
        .harness
        .agent()
        .set_tools(vec![TestTool::text("late", "hi")]);
    ready.prompt("hello").await;
    ready.finish().await;
    let messages = ready.harness.snapshot().messages.clone();
    let has_announcement = messages.iter().any(|message| {
        matches!(
            message,
            Message::System(system)
                if system.tools_added.iter().any(|tool| tool.name == "late")
                    && system.content.is_empty()
        )
    });
    assert!(
        has_announcement,
        "the new tool loadout must reach the model as a system message"
    );

    let request = ready.provider.requests().pop().expect("one request");
    assert!(
        request.tools.iter().any(|tool| tool.name == "late"),
        "the request carries the executable tool set"
    );
    let _ = simple_call("call-1", "late");
}
