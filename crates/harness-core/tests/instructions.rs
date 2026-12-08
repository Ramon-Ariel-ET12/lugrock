//! Composition-supplied prompt sections: how instructions reach the model.

mod support;

use std::collections::BTreeMap;

use harness_core::api::Message;
use harness_core::{Harness, HarnessConfig};

use support::{MockProvider, MockProviderExtension, TurnScript};

async fn harness_with(
    sections: BTreeMap<String, String>,
) -> (Harness, std::sync::Arc<MockProvider>) {
    let provider = MockProvider::new(vec![
        TurnScript::text(&["ok"]),
        TurnScript::text(&["again"]),
    ]);
    let harness = Harness::builder(HarnessConfig {
        prompt_sections: sections,
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(provider.clone()))
    .build()
    .await
    .expect("harness builds");
    (harness, provider)
}

fn sections(harness: &Harness) -> BTreeMap<String, String> {
    harness
        .snapshot()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::System(system) => Some(system.sections.clone()),
            _ => None,
        })
        .expect("a leading system message")
}

#[tokio::test]
async fn a_prompt_section_reaches_the_leading_message_and_the_request() {
    let (harness, provider) = harness_with(BTreeMap::from([(
        "instructions".to_string(),
        "Run ./scripts/check.sh before claiming a change works.".to_string(),
    )]))
    .await;

    let leading = sections(&harness);
    assert!(
        leading["instructions"].contains("./scripts/check.sh"),
        "the section is on the leading message: {leading:?}"
    );
    assert!(
        harness.snapshot().system_prompt.is_empty()
            || !harness.snapshot().system_prompt.contains("check.sh"),
        "the user's system prompt is untouched"
    );

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;
    let request = provider.requests().first().expect("a request").clone();
    let seen = request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => system.sections.get("instructions"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(seen.len(), 1, "one copy reaches the provider");
    assert!(seen[0].contains("check.sh"));
}

#[tokio::test]
async fn a_section_survives_a_reload_because_the_transcript_keeps_it() {
    let (harness, provider) = harness_with(BTreeMap::from([(
        "instructions".to_string(),
        "be brief".to_string(),
    )]))
    .await;
    harness.reload_extensions().await.expect("reload");
    assert_eq!(sections(&harness)["instructions"], "be brief");

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;
    let request = provider.requests().last().expect("a request").clone();
    assert!(
        request.messages.iter().any(|message| matches!(
            message,
            Message::System(system) if system.sections.get("instructions").is_some_and(|text| text == "be brief")
        )),
        "the instruction text is still in the request after a reload"
    );
}

#[tokio::test]
async fn tool_guidance_and_instructions_live_side_by_side() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig {
        prompt_sections: BTreeMap::from([("instructions".to_string(), "rule".to_string())]),
        tools: vec![support::TestTool::text("echo", "x")],
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(provider))
    .build()
    .await
    .expect("harness builds");

    let leading = sections(&harness);
    assert!(leading.contains_key("instructions"));
    assert!(
        leading["tools"].contains("`echo`"),
        "the tool section is added independently of the instructions: {leading:?}"
    );
}

#[tokio::test]
async fn an_empty_section_map_leaves_the_prompt_alone() {
    let (harness, _) = harness_with(BTreeMap::new()).await;
    let snapshot = harness.snapshot();
    let leading = snapshot
        .messages
        .iter()
        .find_map(|message| match message {
            Message::System(system) => Some(&system.sections),
            _ => None,
        })
        .expect("leading message");
    assert!(
        leading
            .keys()
            .all(|name| matches!(name.as_str(), "tools" | "workspace" | "session")),
        "only the runtime's own sections: {leading:?}"
    );
    assert!(
        leading["workspace"].contains("Working directory"),
        "the runtime names the workspace and the session scratch directory: {leading:?}"
    );
}
